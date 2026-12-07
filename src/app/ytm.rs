use super::App;
use super::ytm_account::AccountState;
use crate::core::queue::{QueueSource, RadioContinuation, ytm_track_id};
use crate::core::types::SourceTab;
use crate::core::ytm::model::*;
use crate::core::ytm::thumbnails::ThumbnailLoader;
use crate::core::ytm::worker::{CatalogRequest, CatalogResponse, PageKey};
use crate::ui::text_input::TextField;

const MIX_PREFETCH_THRESHOLD: usize = 18;

#[derive(Clone, Debug)]
pub struct BrowserPage {
    pub target: BrowseTarget,
    pub page: YtmPage,
    pub section: BrowseTarget,
    pub mood: Option<BrowseTarget>,
    pub shelf: usize,
    pub cards: Vec<usize>,
    pub grid_scroll: usize,
    pub grid_columns: usize,
    pub wave_focused: bool,
    pub mood_scroll: usize,
    pub status: YtmShelfStatus,
}

impl BrowserPage {
    fn new(target: BrowseTarget, section: BrowseTarget, mood: Option<BrowseTarget>) -> Self {
        Self {
            wave_focused: target == BrowseTarget::Home,
            target,
            section,
            mood,
            page: YtmPage::default(),
            shelf: 0,
            cards: Vec::new(),
            grid_scroll: 0,
            grid_columns: 1,
            mood_scroll: 0,
            status: YtmShelfStatus::Idle,
        }
    }

    pub fn card(&self) -> usize {
        self.cards.get(self.shelf).copied().unwrap_or_default()
    }

    pub fn grid_index(&self) -> usize {
        self.page
            .shelves
            .iter()
            .take(self.shelf)
            .map(|shelf| shelf.items.len())
            .sum::<usize>()
            + self.card()
    }

    pub fn grid_card(&self, mut index: usize) -> Option<(usize, usize)> {
        for (shelf, row) in self.page.shelves.iter().enumerate() {
            if index < row.items.len() {
                return Some((shelf, index));
            }
            index -= row.items.len();
        }
        None
    }

    pub fn grid_len(&self) -> usize {
        self.page
            .shelves
            .iter()
            .map(|shelf| shelf.items.len())
            .sum()
    }

    fn result(&mut self, result: Result<YtmPage, YtmShelfStatus>) {
        match result {
            Ok(page) => {
                self.cards.resize(page.shelves.len(), 0);
                self.page = page;
                self.status = YtmShelfStatus::Ready;
            }
            Err(status) => self.status = status,
        }
    }
}

pub struct YtmState {
    pub account: AccountState,
    pub current: BrowserPage,
    history: Vec<BrowserPage>,
    pub search: TextField,
    pub thumbnails: ThumbnailLoader,
    pub expanded: bool,
    pub capabilities: YtmCapabilities,
    pub session_generation: u64,
    pub playback_error: Option<String>,
    pub helper_installing: bool,
    pub helper_error: Option<String>,
    pub pagination_status: YtmShelfStatus,
    page_key: u64,
    pending_page: Option<PageKey>,
    pending_shelf: Option<(PageKey, usize)>,
    pending_mix: Option<PageKey>,
    starting_wave: bool,
    mix_tokens: std::collections::HashSet<String>,
    mix_seeds: std::collections::HashSet<String>,
    mix_retry_after: Option<std::time::Instant>,
    mix_waiting_at_eof: bool,
    home_requested: bool,
}

impl Default for YtmState {
    fn default() -> Self {
        Self {
            account: AccountState::default(),
            current: BrowserPage::new(BrowseTarget::Home, BrowseTarget::Home, None),
            history: Vec::new(),
            search: TextField::default(),
            thumbnails: ThumbnailLoader::default(),
            expanded: false,
            capabilities: YtmCapabilities::default(),
            session_generation: 1,
            playback_error: None,
            helper_installing: false,
            helper_error: None,
            pagination_status: YtmShelfStatus::Idle,
            page_key: 0,
            pending_page: None,
            pending_shelf: None,
            pending_mix: None,
            starting_wave: false,
            mix_tokens: Default::default(),
            mix_seeds: Default::default(),
            mix_retry_after: None,
            mix_waiting_at_eof: false,
            home_requested: false,
        }
    }
}

impl YtmState {
    pub fn selected(&self) -> Option<&YtmItem> {
        self.current
            .page
            .shelves
            .get(self.current.shelf)?
            .items
            .get(self.current.card())
    }

    pub fn moods(&self) -> &[MoodChip] {
        if self.current.page.moods.is_empty()
            && (self.current.mood.is_some() || self.current.target == BrowseTarget::Explore)
        {
            if let Some(page) = self
                .history
                .iter()
                .rev()
                .find(|page| !page.page.moods.is_empty())
            {
                return &page.page.moods;
            }
        }
        &self.current.page.moods
    }

    pub fn can_go_back(&self) -> bool {
        !self.history.is_empty()
    }

    pub fn is_extending_mix(&self) -> bool {
        self.pending_mix.is_some()
    }

    pub fn reset_mix(&mut self) {
        self.pending_mix = None;
        self.starting_wave = false;
        self.mix_tokens.clear();
        self.mix_seeds.clear();
        self.mix_retry_after = None;
        self.mix_waiting_at_eof = false;
    }
}

impl App {
    pub fn showing_ytm(&self) -> bool {
        self.active_tab == SourceTab::YouTube && !self.ytm.expanded
    }

    pub(super) fn start_ytm_browser(&mut self) {
        if !self.ytm.home_requested || matches!(self.ytm.current.status, YtmShelfStatus::Failed(_))
        {
            self.ytm.home_requested = true;
            self.request_ytm_page();
        }
    }

    fn ytm_key(&mut self, target: BrowseTarget, page_key: u64) -> PageKey {
        PageKey {
            request_id: self.alloc_req(),
            session_generation: self.ytm.session_generation,
            target,
            page_key,
        }
    }

    fn request_ytm_page(&mut self) {
        let target = self.ytm.current.target.clone();
        let key = self.ytm_key(target, self.ytm.page_key);
        self.ytm.current.status = YtmShelfStatus::Loading;
        self.ytm.pending_page = Some(key.clone());
        if self
            .catalog_tx
            .try_send(CatalogRequest {
                session: self.ytm.account.session.clone(),
                key,
                continuation: None,
            })
            .is_err()
        {
            self.ytm.pending_page = None;
            self.ytm.current.status =
                YtmShelfStatus::Failed("Каталог занят. Повтори запрос".into());
        }
    }

    fn navigate_ytm(
        &mut self,
        target: BrowseTarget,
        section: BrowseTarget,
        mood: Option<BrowseTarget>,
    ) {
        self.hitboxes.invalidate();
        self.search_focused = false;
        self.ytm.playback_error = None;
        self.ytm.page_key += 1;
        self.ytm.pending_page = None;
        self.ytm.pending_shelf = None;
        self.ytm.pagination_status = YtmShelfStatus::Idle;
        let mood_scroll = self.ytm.current.mood_scroll;
        let old_page = std::mem::replace(
            &mut self.ytm.current,
            BrowserPage::new(target, section, mood),
        );
        self.ytm.current.mood_scroll = mood_scroll;
        if self.ytm.history.len() >= 32 {
            self.ytm.history.remove(0);
        }
        self.ytm.history.push(old_page);
        if self.ytm.current.target.needs_account()
            && matches!(
                self.ytm.account.session,
                crate::core::ytm::session::Session::Guest
            )
        {
            return;
        }
        self.request_ytm_page();
    }

    pub(super) fn reset_ytm_for_account(&mut self, was_signed_in: bool) {
        self.ytm.session_generation = self.ytm.session_generation.wrapping_add(1);
        crate::core::stream::youtube::clear_resolved_cache();
        self.ytm.page_key += 1;
        self.ytm.history.clear();
        self.ytm.current = BrowserPage::new(BrowseTarget::Home, BrowseTarget::Home, None);
        self.ytm.thumbnails = ThumbnailLoader::default();
        self.ytm.pending_page = None;
        self.ytm.pending_shelf = None;
        self.ytm.reset_mix();
        self.ytm.pagination_status = YtmShelfStatus::Idle;
        self.ytm.playback_error = None;
        self.ytm.home_requested = false;
        self.queue.continuation = None;
        if was_signed_in {
            self.discard_ytm_playback();
            self.status_msg = None;
        } else if self
            .queue
            .current()
            .is_some_and(|entry| matches!(entry.source, QueueSource::Ytm(_)))
        {
            self.reset_queue_requests();
        }
        self.hitboxes.invalidate();
        if self.active_tab == SourceTab::YouTube {
            self.start_ytm_browser();
        }
    }

    pub(super) fn refresh_ytm_after_edit(&mut self, action: &Mutation) {
        let target = &self.ytm.current.target;
        let reload = match action {
            Mutation::Create(_) => *target == BrowseTarget::Library,
            Mutation::Add { playlist, .. } | Mutation::Remove { playlist, .. } => {
                target == playlist
            }
            Mutation::Rate { .. } => *target == BrowseTarget::Likes,
        };
        // Refresh previously visited private collections when next opened.
        for page in &mut self.ytm.history {
            if matches!(
                page.target,
                BrowseTarget::Library
                    | BrowseTarget::Likes
                    | BrowseTarget::Playlist(_)
                    | BrowseTarget::DataPlaylist(_)
            ) {
                page.status = YtmShelfStatus::Loading;
                page.page = YtmPage::default();
                page.cards.clear();
            }
        }
        if reload {
            self.ytm.pending_shelf = None;
            self.ytm.current.shelf = 0;
            self.ytm.current.cards.clear();
            self.request_ytm_page();
        }
    }

    pub fn ytm_section(&mut self, section: BrowseTarget) {
        if self.ytm.current.target == section
            && matches!(self.ytm.current.status, YtmShelfStatus::Ready)
        {
            return;
        }
        self.navigate_ytm(section.clone(), section, None);
    }

    pub fn ytm_mood(&mut self, index: usize) {
        if let Some(chip) = self.ytm.moods().get(index) {
            let target = chip.target.clone();
            if self.ytm.current.mood.as_ref() == Some(&target) {
                self.ytm_back();
            } else {
                self.navigate_ytm(
                    target.clone(),
                    self.ytm.current.section.clone(),
                    Some(target),
                );
            }
        }
    }

    pub fn ytm_back(&mut self) {
        if let Some(page) = self.ytm.history.pop() {
            self.search_focused = false;
            self.hitboxes.invalidate();
            self.ytm.page_key += 1;
            self.ytm.pending_page = None;
            self.ytm.pending_shelf = None;
            self.ytm.playback_error = None;
            self.ytm.pagination_status = YtmShelfStatus::Idle;
            self.ytm.current = page;
            if self.ytm.current.status == YtmShelfStatus::Loading {
                self.request_ytm_page();
            }
        }
    }

    pub(super) fn submit_ytm_search(&mut self) {
        match BrowseTarget::from_input(self.ytm.search.as_str()) {
            Ok(target) => self.navigate_ytm(target, self.ytm.current.section.clone(), None),
            Err(message) => self.ytm.playback_error = Some(message.into()),
        }
    }

    pub fn ytm_move_grid(&mut self, horizontal: isize, vertical: isize) {
        let page = &self.ytm.current;
        let count = page.grid_len();
        if count == 0 {
            return;
        }
        let index = page.grid_index();
        if page.wave_focused {
            if horizontal > 0 || vertical > 0 {
                let (shelf, card) = page.grid_card(index.min(count - 1)).unwrap();
                self.ytm_focus_card(shelf, card);
            }
        } else if vertical < 0 && index < page.grid_columns && page.target == BrowseTarget::Home {
            self.hitboxes.invalidate();
            self.ytm.current.wave_focused = true;
        } else {
            let delta = horizontal + vertical * page.grid_columns as isize;
            let next = index.saturating_add_signed(delta);
            let request_more = next >= count && delta > 0;
            let (shelf, card) = page.grid_card(next.min(count - 1)).unwrap();
            self.ytm_focus_card(shelf, card);
            if request_more {
                self.ytm_load_more(shelf);
            }
        }
    }

    pub fn ytm_move_card(&mut self, shelf: usize, delta: isize) {
        if let Some(items) = self.ytm.current.page.shelves.get(shelf) {
            let card = self.ytm.current.cards[shelf].saturating_add_signed(delta);
            let more = delta > 0 && card >= items.items.len();
            self.ytm_focus_card(shelf, card.min(items.items.len().saturating_sub(1)));
            if more {
                self.ytm_load_more(shelf);
            }
        }
    }

    pub fn ytm_focus_card(&mut self, shelf: usize, card: usize) {
        self.search_focused = false;
        self.hitboxes.invalidate();
        if let Some(selected) = self.ytm.current.cards.get_mut(shelf) {
            *selected = card;
            self.ytm.current.shelf = shelf;
            self.ytm.current.wave_focused = false;
        }
    }

    pub fn ytm_activate(&mut self) {
        if matches!(
            self.ytm.current.status,
            YtmShelfStatus::Failed(_) | YtmShelfStatus::ChangedSchema
        ) && self.ytm.pending_page.is_none()
        {
            self.request_ytm_page();
            return;
        }
        if self.ytm.current.wave_focused {
            self.ytm_play_wave();
            return;
        }
        match self.ytm.selected().cloned() {
            Some(YtmItem::Collection { target, .. }) => self.navigate_ytm(
                target,
                self.ytm.current.section.clone(),
                self.ytm.current.mood.clone(),
            ),
            Some(YtmItem::Track {
                video_id, radio, ..
            }) => {
                self.ytm.playback_error = None;
                let current = &self.ytm.current;
                let shelf = &current.page.shelves[current.shelf];
                let start = shelf.items[..current.card()]
                    .iter()
                    .filter(|item| matches!(item, YtmItem::Track { .. }))
                    .count();
                let entries = queue_tracks(&shelf.items);
                let continuation = matches!(current.target, BrowseTarget::Watch { .. })
                    .then(|| {
                        shelf.continuation.clone().map(|token| RadioContinuation {
                            target: current.target.clone(),
                            token,
                        })
                    })
                    .flatten();
                let mix = matches!(current.target, BrowseTarget::Watch { .. });
                let auto_radio = entries.len() == 1 && !mix;
                self.start_queue(entries, start, false, continuation, mix || auto_radio);
                if auto_radio {
                    self.ytm.mix_seeds.insert(video_id.clone());
                    let key = self.ytm_key(wave_target(video_id, radio), self.queue.revision);
                    if self
                        .catalog_tx
                        .try_send(CatalogRequest {
                            session: self.ytm.account.session.clone(),
                            key: key.clone(),
                            continuation: None,
                        })
                        .is_ok()
                    {
                        self.ytm.pending_mix = Some(key);
                    }
                    self.queue.auto_extend = true;
                } else {
                    self.queue.auto_extend = true;
                    self.prefetch_mix();
                }
            }
            None => {}
        }
    }

    pub fn ytm_start_mix(&mut self) {
        if let Some(YtmItem::Track {
            video_id, radio, ..
        }) = self.ytm.selected().cloned()
        {
            self.navigate_ytm(
                wave_target(video_id, radio),
                self.ytm.current.section.clone(),
                None,
            );
        }
    }

    pub fn ytm_play_wave(&mut self) {
        self.search_focused = false;
        self.ytm.current.wave_focused = true;
        self.hitboxes.invalidate();
        if self.ytm.account.session.cookies().is_some() {
            if self.ytm.starting_wave {
                return;
            }
            self.ytm.reset_mix();
            self.queue.continuation = None;
            let key = self.ytm_key(BrowseTarget::Wave, self.queue.revision);
            if self
                .catalog_tx
                .try_send(CatalogRequest {
                    session: self.ytm.account.session.clone(),
                    key: key.clone(),
                    continuation: None,
                })
                .is_ok()
            {
                self.ytm.starting_wave = true;
                self.ytm.pending_mix = Some(key);
                self.set_status("Загружаю персональную «Мою волну»…");
            } else {
                self.set_status("Каталог занят. Повтори запуск «Моей волны»");
            }
            return;
        }
        let seed = self
            .ytm
            .selected()
            .into_iter()
            .chain(
                self.ytm
                    .current
                    .page
                    .shelves
                    .iter()
                    .flat_map(|shelf| &shelf.items),
            )
            .find_map(|card| match card {
                YtmItem::Track {
                    video_id,
                    item,
                    radio,
                    ..
                } => Some((item.clone(), wave_target(video_id.clone(), radio.clone()))),
                YtmItem::Collection { .. } => None,
            })
            .or_else(|| {
                let QueueSource::Ytm(item) = &self.queue.current()?.source else {
                    return None;
                };
                Some((item.clone(), wave_target(item.id.clone(), None)))
            });
        let Some((item, target)) = seed else {
            self.set_status("Для «Моей волны» нужен доступный трек");
            return;
        };
        self.ytm.playback_error = None;
        let seed_id = item.id.clone();
        self.start_queue(
            vec![(ytm_track_id(&item.id), QueueSource::Ytm(item))],
            0,
            true,
            None,
            true,
        );
        self.ytm.mix_seeds.insert(seed_id);
        let key = self.ytm_key(target, self.queue.revision);
        if self
            .catalog_tx
            .try_send(CatalogRequest {
                session: self.ytm.account.session.clone(),
                key: key.clone(),
                continuation: None,
            })
            .is_ok()
        {
            self.ytm.pending_mix = Some(key);
        } else {
            self.set_status("Не удалось загрузить продолжение «Моей волны»");
        }
        self.queue.auto_extend = true;
    }

    fn ytm_load_more(&mut self, shelf: usize) {
        if self.ytm.pending_shelf.is_some() {
            return;
        }
        let Some(token) = self.ytm.current.page.shelves[shelf].continuation.clone() else {
            return;
        };
        let key = self.ytm_key(self.ytm.current.target.clone(), self.ytm.page_key);
        if self
            .catalog_tx
            .try_send(CatalogRequest {
                session: self.ytm.account.session.clone(),
                key: key.clone(),
                continuation: Some(token),
            })
            .is_ok()
        {
            self.ytm.pending_shelf = Some((key, shelf));
            self.ytm.pagination_status = YtmShelfStatus::Loading;
        }
    }

    pub(super) fn prefetch_mix(&mut self) {
        if self.queue.remaining() > MIX_PREFETCH_THRESHOLD || self.ytm.pending_mix.is_some() {
            return;
        }
        self.dispatch_mix_extension(false);
    }

    pub fn queue_extend_now(&mut self) {
        if self.ytm.pending_mix.is_some() {
            self.set_status("Подгрузка волны уже идёт…");
            return;
        }
        let has_ytm = self
            .queue
            .entries()
            .iter()
            .any(|entry| matches!(entry.source, QueueSource::Ytm(_)));
        if !has_ytm {
            self.set_status("Волна доступна для треков YouTube Music");
            return;
        }
        self.queue.auto_extend = true;
        self.ytm.mix_retry_after = None;
        self.dispatch_mix_extension(true);
        if self.ytm.pending_mix.is_some() {
            self.set_status("Подгружаю треки в очередь…");
        }
    }

    fn dispatch_mix_extension(&mut self, force: bool) {
        if self.ytm.pending_mix.is_some() {
            return;
        }
        if !force
            && self
                .ytm
                .mix_retry_after
                .is_some_and(|retry_at| std::time::Instant::now() < retry_at)
        {
            return;
        }
        if let Some(continuation) = self.queue.continuation.take() {
            if self.ytm.mix_tokens.insert(continuation.token.0.clone()) {
                let key = self.ytm_key(continuation.target, self.queue.revision);
                let request = CatalogRequest {
                    session: self.ytm.account.session.clone(),
                    key: key.clone(),
                    continuation: Some(continuation.token),
                };
                match self.catalog_tx.try_send(request) {
                    Ok(()) => self.ytm.pending_mix = Some(key),
                    Err(crossbeam_channel::TrySendError::Full(request)) => {
                        if let Some(token) = request.continuation {
                            self.ytm.mix_tokens.remove(&token.0);
                            self.queue.continuation = Some(RadioContinuation {
                                target: key.target,
                                token,
                            });
                        }
                    }
                    Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                        self.set_status("Не удалось загрузить продолжение «Моей волны»")
                    }
                }
                return;
            }
        }

        if !self.queue.auto_extend
            || (!force && self.config.repeat == crate::core::types::RepeatMode::One)
        {
            return;
        }

        let mut seed_id = self
            .queue
            .entries()
            .iter()
            .rev()
            .find_map(|entry| match &entry.source {
                QueueSource::Ytm(item) if !self.ytm.mix_seeds.contains(&item.id) => {
                    Some(item.id.clone())
                }
                _ => None,
            });
        if seed_id.is_none() && force {
            self.ytm.mix_seeds.clear();
            seed_id = self
                .queue
                .current()
                .and_then(|entry| match &entry.source {
                    QueueSource::Ytm(item) => Some(item.id.clone()),
                    _ => None,
                })
                .or_else(|| {
                    self.queue
                        .entries()
                        .iter()
                        .rev()
                        .find_map(|entry| match &entry.source {
                            QueueSource::Ytm(item) => Some(item.id.clone()),
                            _ => None,
                        })
                });
        }
        let Some(seed_id) = seed_id else {
            return;
        };
        if !self.ytm.mix_seeds.insert(seed_id.clone()) {
            return;
        }
        let key = self.ytm_key(wave_target(seed_id.clone(), None), self.queue.revision);
        let request = CatalogRequest {
            session: self.ytm.account.session.clone(),
            key: key.clone(),
            continuation: None,
        };
        match self.catalog_tx.try_send(request) {
            Ok(()) => self.ytm.pending_mix = Some(key),
            Err(crossbeam_channel::TrySendError::Full(_)) => {
                self.ytm.mix_seeds.remove(&seed_id);
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                self.set_status("Не удалось загрузить продолжение «Моей волны»")
            }
        }
    }

    pub(super) fn wait_for_mix(&mut self) {
        if self.ytm.pending_mix.is_none() {
            self.prefetch_mix();
        }
        if self.ytm.pending_mix.is_some() || self.queue.continuation.is_some() {
            self.ytm.mix_waiting_at_eof = true;
        }
    }

    pub(super) fn handle_catalog(&mut self, response: CatalogResponse) {
        if response.key.session_generation != self.ytm.session_generation {
            return;
        }
        if response.key.target == BrowseTarget::Likes
            && let Ok(ref page) = response.result
        {
            for shelf in &page.shelves {
                for item in &shelf.items {
                    if let YtmItem::Track { video_id, .. } = item {
                        self.ytm_liked_ids.insert(video_id.clone());
                    }
                }
            }
        }
        if self.ytm.pending_page.as_ref() == Some(&response.key) {
            self.ytm.pending_page = None;
            self.ytm.current.result(response.result);
            self.hitboxes.invalidate();
        } else if self
            .ytm
            .pending_shelf
            .as_ref()
            .is_some_and(|(key, _)| key == &response.key)
        {
            let (_, shelf) = self.ytm.pending_shelf.take().unwrap();
            let shelf = &mut self.ytm.current.page.shelves[shelf];
            match response.result {
                Ok(page) => {
                    let old_token = shelf.continuation.take();
                    shelf.continuation = page
                        .shelves
                        .iter()
                        .find_map(|shelf| shelf.continuation.clone())
                        .filter(|token| Some(token) != old_token.as_ref());
                    shelf
                        .items
                        .extend(page.shelves.into_iter().flat_map(|shelf| shelf.items));
                    self.ytm.pagination_status = YtmShelfStatus::Ready;
                }
                Err(status) => {
                    shelf.continuation = None;
                    self.ytm.pagination_status = status;
                }
            }
            self.hitboxes.invalidate();
        } else if self.ytm.pending_mix.as_ref() == Some(&response.key) {
            self.ytm.pending_mix = None;
            let waiting = std::mem::take(&mut self.ytm.mix_waiting_at_eof);
            let starting = std::mem::take(&mut self.ytm.starting_wave);
            match response.result {
                Ok(page) => {
                    let tracks: Vec<_> = page
                        .shelves
                        .iter()
                        .flat_map(|shelf| queue_tracks(&shelf.items))
                        .collect();
                    let mut seen = std::collections::HashSet::new();
                    let tracks: Vec<_> = tracks
                        .into_iter()
                        .filter(|(id, _)| {
                            (starting || !self.queue.contains_track(*id)) && seen.insert(*id)
                        })
                        .collect();
                    let continuation = page
                        .shelves
                        .into_iter()
                        .find_map(|shelf| shelf.continuation)
                        .filter(|token| !self.ytm.mix_tokens.contains(&token.0))
                        .map(|token| RadioContinuation {
                            target: response.key.target,
                            token,
                        });
                    if starting {
                        if tracks.is_empty() {
                            self.set_status("Персональная «Моя волна» не вернула треки");
                        } else {
                            self.start_queue(tracks, 0, true, continuation, true);
                            self.queue.auto_extend = true;
                            self.prefetch_mix();
                        }
                        return;
                    }
                    self.ytm.mix_retry_after = None;
                    self.queue.append(tracks);
                    self.queue.continuation = continuation;
                    if self.queue.remaining() == 0
                        && self.queue.continuation.is_none()
                        && self.ytm.pending_mix.is_none()
                    {
                        self.set_status("Новых треков в продолжении «Моей волны» нет");
                    }
                    if waiting {
                        self.handle_track_ended();
                    } else {
                        self.prime_next_track();
                    }
                }
                Err(status) => {
                    self.ytm.mix_retry_after =
                        Some(std::time::Instant::now() + std::time::Duration::from_secs(15));
                    self.set_status(
                        status
                            .message()
                            .unwrap_or("Продолжение «Моей волны» недоступно"),
                    );
                }
            }
        }
    }
}

fn wave_target(video_id: String, radio: Option<BrowseTarget>) -> BrowseTarget {
    radio.unwrap_or_else(|| BrowseTarget::Watch {
        playlist_id: Some(format!("RDAMVM{video_id}")),
        video_id,
        params: None,
    })
}

fn queue_tracks(items: &[YtmItem]) -> Vec<(u64, QueueSource)> {
    items
        .iter()
        .filter_map(|item| match item {
            YtmItem::Track { video_id, item, .. } => {
                Some((ytm_track_id(video_id), QueueSource::Ytm(item.clone())))
            }
            YtmItem::Collection { .. } => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crossbeam_channel::bounded;

    fn page(title: &str) -> YtmPage {
        YtmPage {
            title: title.into(),
            ..YtmPage::default()
        }
    }

    #[test]
    fn enter_shows_top_result_and_album_in_the_search_grid() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use ratatui::{Terminal, backend::TestBackend};

        let (mut app, _, _) = App::for_test(AppConfig::default());
        let (requests, catalog) = bounded(8);
        app.catalog_tx = requests;
        app.switch_tab(SourceTab::YouTube);
        catalog.try_recv().unwrap();
        app.search_focused = true;
        app.ytm.search.set("night dr");
        crate::ui::input::handle_event(
            &mut app,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        );
        let request = catalog.try_recv().unwrap();
        assert_eq!(request.key.target, BrowseTarget::Search("night dr".into()));
        assert!(!app.search_focused);

        app.handle_catalog(CatalogResponse {
            key: request.key,
            result: Ok(YtmPage {
                shelves: vec![
                    YtmShelf {
                        title: "Лучший результат".into(),
                        items: vec![track(
                            "SampleID001",
                            "Night Drive".into(),
                            "Artist".into(),
                            None,
                            None,
                            None,
                        )],
                        continuation: None,
                    },
                    YtmShelf {
                        title: "Albums".into(),
                        items: vec![YtmItem::Collection {
                            title: "Night Album".into(),
                            subtitle: "Artist".into(),
                            thumbnail: None,
                            target: BrowseTarget::Browse {
                                id: "MPREnight".into(),
                                params: None,
                            },
                            editable: false,
                        }],
                        continuation: None,
                    },
                ],
                ..YtmPage::default()
            }),
        });
        assert_eq!(app.ytm.selected().unwrap().title(), "Night Drive");
        assert_eq!(app.ytm.current.grid_len(), 2);

        let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("Night Drive"));
        assert!(screen.contains("Night Album"));
    }

    #[test]
    fn obsolete_catalog_response_cannot_replace_the_active_search_or_history() {
        let (mut app, audio, _) = App::for_test(AppConfig::default());
        let (requests, catalog) = bounded(8);
        app.catalog_tx = requests;
        app.switch_tab(SourceTab::YouTube);
        let home = catalog.try_recv().unwrap();
        app.handle_catalog(CatalogResponse {
            key: home.key,
            result: Ok(page("Home")),
        });
        app.ytm.search.set("Old");
        app.submit_search();
        let old = catalog.try_recv().unwrap().key;
        app.ytm.search.set("New");
        app.submit_search();
        let new = catalog.try_recv().unwrap().key;
        let mut wrong_generation = new.clone();
        wrong_generation.session_generation += 1;
        app.handle_catalog(CatalogResponse {
            key: wrong_generation,
            result: Ok(page("Wrong session")),
        });
        let mut wrong_page = new.clone();
        wrong_page.page_key += 1;
        app.handle_catalog(CatalogResponse {
            key: wrong_page,
            result: Ok(page("Wrong page")),
        });
        let mut wrong_target = new.clone();
        wrong_target.target = BrowseTarget::Explore;
        app.handle_catalog(CatalogResponse {
            key: wrong_target,
            result: Ok(page("Wrong target")),
        });
        assert_eq!(app.ytm.current.status, YtmShelfStatus::Loading);
        app.handle_catalog(CatalogResponse {
            key: new,
            result: Ok(page("New")),
        });
        app.handle_catalog(CatalogResponse {
            key: old,
            result: Ok(page("Late")),
        });
        assert_eq!(app.ytm.current.page.title, "New");
        assert_eq!(app.active_tab, SourceTab::YouTube);
        assert!(audio.try_recv().is_err());

        app.ytm_back();
        let restored = catalog.try_recv().unwrap().key;
        assert_eq!(restored.target, BrowseTarget::Search("Old".into()));
        app.ytm_back();
        app.handle_catalog(CatalogResponse {
            key: restored,
            result: Ok(page("Even later")),
        });
        assert_eq!(app.ytm.current.page.title, "Home");
    }

    #[test]
    fn guest_nav_search_and_collection_actions_are_independent_of_helper() {
        let (mut app, audio, _) = App::for_test(AppConfig::default());
        let (requests, catalog) = bounded(8);
        app.catalog_tx = requests;
        app.switch_tab(SourceTab::YouTube);
        let initial = catalog.try_recv().unwrap();
        let target = BrowseTarget::Browse {
            id: "MPREanon".into(),
            params: None,
        };
        app.handle_catalog(CatalogResponse {
            key: initial.key,
            result: Ok(YtmPage {
                shelves: vec![YtmShelf {
                    title: "Albums".into(),
                    continuation: None,
                    items: vec![YtmItem::Collection {
                        title: "Album".into(),
                        subtitle: String::new(),
                        thumbnail: None,
                        target: target.clone(),
                        editable: false,
                    }],
                }],
                ..YtmPage::default()
            }),
        });
        app.ytm_focus_card(0, 0);
        app.ytm_activate();
        let collection = catalog.try_recv().unwrap();
        assert_eq!(collection.key.target, target);
        app.handle_catalog(CatalogResponse {
            key: collection.key,
            result: Ok(YtmPage {
                shelves: vec![YtmShelf {
                    title: "Tracks".into(),
                    continuation: Some(Continuation("anon".into())),
                    items: vec![track(
                        "SampleID001",
                        "Title".into(),
                        "Artist".into(),
                        None,
                        None,
                        None,
                    )],
                }],
                ..YtmPage::default()
            }),
        });
        app.ytm_move_card(0, 1);
        let more = catalog.try_recv().unwrap();
        assert_eq!(more.continuation, Some(Continuation("anon".into())));
        app.ytm_move_card(0, 1);
        assert!(catalog.try_recv().is_err());
        app.ytm_back();
        app.handle_catalog(CatalogResponse {
            key: more.key,
            result: Ok(page("Late continuation")),
        });
        assert_eq!(app.ytm.selected().unwrap().title(), "Album");

        app.ytm_section(BrowseTarget::Likes);
        assert!(app.ytm.current.target.needs_account());
        assert!(catalog.try_recv().is_err());
        app.ytm.search.set("https://outside.invalid/audio");
        app.submit_search();
        assert!(app.ytm.playback_error.is_some());
        assert!(catalog.try_recv().is_err());
        app.ytm.search.set("https://youtu.be/SampleID001");
        app.submit_search();
        assert_eq!(
            catalog.try_recv().unwrap().key.target,
            BrowseTarget::Video("SampleID001".into())
        );
        assert!(audio.try_recv().is_err());
    }

    #[test]
    fn wave_starts_the_seed_before_radio_results_and_appends_the_followup_tracks() {
        let (mut app, _, _) = App::for_test(AppConfig::default());
        let (requests, catalog) = bounded(8);
        let (resolver, playback) = bounded(8);
        app.catalog_tx = requests;
        app.resolve_tx = resolver;
        let seed = track(
            "SampleID001",
            "Seed".into(),
            "Artist".into(),
            None,
            None,
            None,
        );
        let followup = track(
            "SampleID002",
            "Followup".into(),
            "Artist".into(),
            None,
            None,
            None,
        );
        app.ytm.current.result(Ok(YtmPage {
            shelves: vec![YtmShelf {
                title: "Recommendations".into(),
                items: vec![seed.clone()],
                continuation: None,
            }],
            ..YtmPage::default()
        }));

        app.ytm_activate();
        assert_eq!(playback.try_recv().unwrap().item.id, "SampleID001");
        let request = catalog.try_recv().unwrap();
        assert!(request.continuation.is_none());
        assert_eq!(request.key.target, wave_target("SampleID001".into(), None));
        app.handle_catalog(CatalogResponse {
            key: request.key,
            result: Ok(YtmPage {
                shelves: vec![YtmShelf {
                    title: "Radio".into(),
                    items: vec![seed, followup],
                    continuation: Some(Continuation("radio-more".into())),
                }],
                ..YtmPage::default()
            }),
        });
        assert_eq!(
            app.queue.track_ids(),
            [ytm_track_id("SampleID001"), ytm_track_id("SampleID002")]
        );
        assert_eq!(
            app.queue.continuation.as_ref().unwrap().token.0,
            "radio-more"
        );
        assert!(app.queue.is_mix);
    }

    #[test]
    fn mix_continuation_deduplicates_only_added_tracks_and_is_scoped_to_its_queue() {
        let (mut app, _, _) = App::for_test(AppConfig::default());
        let (requests, catalog) = bounded(8);
        app.catalog_tx = requests;
        let (resolver, _resolve) = bounded(8);
        app.resolve_tx = resolver;
        let seed = track(
            "SampleID001",
            "Title".into(),
            "Artist".into(),
            None,
            None,
            None,
        );
        let extra = track(
            "SampleID002",
            "Extra".into(),
            "Artist".into(),
            None,
            None,
            None,
        );
        let target = BrowseTarget::Watch {
            video_id: "SampleID001".into(),
            playlist_id: None,
            params: None,
        };
        let continuation = || {
            Some(RadioContinuation {
                target: target.clone(),
                token: Continuation("next".into()),
            })
        };
        app.start_queue(
            queue_tracks(&[seed.clone(), seed.clone()]),
            0,
            true,
            continuation(),
            true,
        );
        let first = catalog.try_recv().unwrap();
        app.prefetch_mix();
        assert!(catalog.try_recv().is_err());
        app.handle_catalog(CatalogResponse {
            key: first.key,
            result: Ok(YtmPage {
                shelves: vec![YtmShelf {
                    title: "More".into(),
                    items: vec![seed.clone(), extra.clone(), extra],
                    continuation: None,
                }],
                ..YtmPage::default()
            }),
        });
        assert_eq!(
            app.queue.track_ids(),
            [
                ytm_track_id("SampleID001"),
                ytm_track_id("SampleID001"),
                ytm_track_id("SampleID002")
            ]
        );
        assert_ne!(
            app.queue.entry(0).unwrap().id,
            app.queue.entry(1).unwrap().id
        );

        app.start_queue(
            queue_tracks(std::slice::from_ref(&seed)),
            0,
            true,
            continuation(),
            true,
        );
        let stale = catalog.try_recv().unwrap();
        app.start_queue(queue_tracks(&[seed]), 0, true, None, false);
        app.handle_catalog(CatalogResponse {
            key: stale.key,
            result: Err(YtmShelfStatus::Failed("Stale warning".into())),
        });
        assert_eq!(app.queue.track_ids(), [ytm_track_id("SampleID001")]);
        assert_ne!(
            app.status_msg.as_ref().map(|(text, _)| text.as_str()),
            Some("Stale warning")
        );
    }

    #[test]
    fn activating_single_track_ytm_shelf_auto_enqueues_radio_followup() {
        let (mut app, _, _) = App::for_test(AppConfig::default());
        let (requests, catalog) = bounded(8);
        let (resolver, playback) = bounded(8);
        app.catalog_tx = requests;
        app.resolve_tx = resolver;

        let seed = track(
            "SampleID001",
            "Seed".into(),
            "Artist".into(),
            None,
            None,
            None,
        );
        let followup = track(
            "SampleID002",
            "Followup".into(),
            "Artist".into(),
            None,
            None,
            None,
        );
        app.ytm.current.target = BrowseTarget::Search("Seed".into());
        app.ytm.current.wave_focused = false;
        app.ytm.current.result(Ok(YtmPage {
            shelves: vec![YtmShelf {
                title: "Tracks".into(),
                items: vec![seed.clone()],
                continuation: None,
            }],
            ..YtmPage::default()
        }));

        app.ytm_activate();
        assert_eq!(playback.try_recv().unwrap().item.id, "SampleID001");
        let request = catalog.try_recv().unwrap();
        assert_eq!(request.key.target, wave_target("SampleID001".into(), None));
        app.handle_catalog(CatalogResponse {
            key: request.key,
            result: Ok(YtmPage {
                shelves: vec![YtmShelf {
                    title: "Radio".into(),
                    items: vec![seed, followup],
                    continuation: Some(Continuation("radio-next".into())),
                }],
                ..YtmPage::default()
            }),
        });
        assert_eq!(
            app.queue.track_ids(),
            [ytm_track_id("SampleID001"), ytm_track_id("SampleID002")]
        );
        assert!(app.queue.is_mix);
    }

    #[test]
    fn multi_track_ytm_shelf_auto_extends_past_17_tracks_when_continuation_missing() {
        let (mut app, _, _) = App::for_test(AppConfig::default());
        let (requests, catalog) = bounded(8);
        let (resolver, _playback) = bounded(8);
        app.catalog_tx = requests;
        app.resolve_tx = resolver;

        let shelf_tracks: Vec<_> = (1..=17)
            .map(|i| {
                track(
                    &format!("ShelfID{i:04}"),
                    format!("Track {i}"),
                    "Artist".into(),
                    None,
                    None,
                    None,
                )
            })
            .collect();

        app.ytm.current.target = BrowseTarget::Home;
        app.ytm.current.wave_focused = false;
        app.ytm.current.result(Ok(YtmPage {
            shelves: vec![YtmShelf {
                title: "Подборка".into(),
                items: shelf_tracks,
                continuation: None,
            }],
            ..YtmPage::default()
        }));

        app.ytm_activate();
        assert!(app.queue.auto_extend);
        let request = catalog.try_recv().unwrap();
        assert_eq!(request.key.target, wave_target("ShelfID0017".into(), None));

        app.handle_catalog(CatalogResponse {
            key: request.key,
            result: Ok(YtmPage {
                shelves: vec![YtmShelf {
                    title: "Radio".into(),
                    items: vec![
                        track("ExtraID0018", "Extra 18".into(), "Artist".into(), None, None, None),
                        track("ExtraID0019", "Extra 19".into(), "Artist".into(), None, None, None),
                    ],
                    continuation: None,
                }],
                ..YtmPage::default()
            }),
        });
        assert_eq!(app.queue.len(), 19);

        app.prefetch_mix();
        let next_seed = catalog.try_recv().unwrap();
        assert_eq!(next_seed.key.target, wave_target("ExtraID0019".into(), None));
    }

    #[test]
    fn auto_extend_works_even_when_repeat_all_is_enabled() {
        use crate::core::types::RepeatMode;

        let (mut app, _, _) = App::for_test(AppConfig::default());
        let (requests, catalog) = bounded(8);
        let (resolver, _playback) = bounded(8);
        app.catalog_tx = requests;
        app.resolve_tx = resolver;
        app.config.repeat = RepeatMode::All;

        let shelf_tracks: Vec<_> = (1..=13)
            .map(|i| {
                track(
                    &format!("RptAllID{i:03}"),
                    format!("Track {i}"),
                    "Artist".into(),
                    None,
                    None,
                    None,
                )
            })
            .collect();

        app.ytm.current.target = BrowseTarget::Home;
        app.ytm.current.wave_focused = false;
        app.ytm.current.result(Ok(YtmPage {
            shelves: vec![YtmShelf {
                title: "Подборка".into(),
                items: shelf_tracks,
                continuation: None,
            }],
            ..YtmPage::default()
        }));

        app.ytm_activate();
        assert!(app.queue.auto_extend);
        let request = catalog.try_recv().unwrap();
        assert_eq!(request.key.target, wave_target("RptAllID013".into(), None));

        app.queue.move_to(12);
        assert_eq!(app.queue.next(RepeatMode::All, true), None);
    }
}
