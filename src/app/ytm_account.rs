use super::App;
use crate::core::ytm::{
    cookies::{Browser, CookieJar, from_browser},
    innertube,
    model::{BrowseTarget, Mutation, YtmItem},
    oauth::{Credentials, OAuth, UserCode},
    secrets::{SecretStore, StoredSession},
    session::{EditResult, Session},
};
use crate::ui::text_input::TextField;
use crossbeam_channel::{Receiver, Sender, TryRecvError, unbounded};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountAction {
    Device,
    BrowserCookies,
    CookieFile,
    Logout,
    Save,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollectionAction {
    Library,
    Likes,
    Create,
    Add,
    Remove,
    Like,
    Unlike,
}

pub enum Dialog {
    Edit(Form),
    Waiting {
        code: Option<UserCode>,
    },
    Collections,
    Choose {
        video_id: String,
        lists: Vec<(String, BrowseTarget)>,
        selected: usize,
    },
}

#[derive(Clone, Copy)]
pub enum FormKind {
    OAuth,
    Browser,
    File,
    Create,
}

pub struct Form {
    pub kind: FormKind,
    pub fields: Vec<TextField>,
    pub focus: usize,
    pub choice: usize,
}

impl Form {
    fn new(kind: FormKind, values: &[&str]) -> Self {
        let fields = values
            .iter()
            .map(|value| {
                let mut field = TextField::default();
                field.set(value);
                field
            })
            .collect();
        Self {
            kind,
            fields,
            focus: 0,
            choice: 0,
        }
    }

    pub fn choices(&self) -> &'static [&'static str] {
        match self.kind {
            FormKind::OAuth => &["Чтение и запись", "Только чтение"],
            FormKind::Browser => &["Firefox", "Chrome", "Edge", "Vivaldi"],
            FormKind::File | FormKind::Create => &[],
        }
    }

    pub fn field(&mut self) -> Option<&mut TextField> {
        let shift = usize::from(!self.choices().is_empty());
        self.focus
            .checked_sub(shift)
            .and_then(|i| self.fields.get_mut(i))
    }

    pub fn labels(&self) -> &'static [&'static str] {
        match self.kind {
            FormKind::OAuth => &["Client ID", "Client secret"],
            FormKind::Browser => &["Профиль браузера (необязательно)", "Номер аккаунта Google"],
            FormKind::File => &["Путь к cookies.txt", "Номер аккаунта Google"],
            FormKind::Create => &["Название приватного плейлиста"],
        }
    }
}

enum Login {
    OAuth(Credentials, bool),
    Browser(Browser, String, u16),
    File(PathBuf, u16),
    Restore(PathBuf),
}

impl Login {
    fn connect(
        self,
        agent: &ureq::Agent,
        cancel: Arc<AtomicBool>,
        tx: &Sender<AccountEvent>,
    ) -> Result<Option<Session>, &'static str> {
        let stored = match self {
            Self::OAuth(credentials, write_scope) => {
                let tokens =
                    OAuth::new(agent).login(&credentials, write_scope, &cancel, |code| {
                        let _ = tx.send(AccountEvent::Code(code));
                    })?;
                StoredSession::OAuth {
                    credentials,
                    tokens,
                }
            }
            Self::Browser(browser, profile, user) => {
                StoredSession::Cookies(from_browser(browser, &profile, user, &cancel)?)
            }
            Self::File(path, user) => StoredSession::Cookies(CookieJar::read(&path, user)?),
            Self::Restore(dir) => {
                let Some(stored) = SecretStore::new(&dir)
                    .load()
                    .map_err(|_| "Не удалось восстановить сессию YouTube")?
                else {
                    return Ok(None);
                };
                stored
            }
        };
        if cancel.load(Ordering::Acquire) {
            return Err("Вход отменён");
        }
        Session::verify(agent, stored, cancel).map(Some)
    }
}

enum AccountEvent {
    Code(UserCode),
    Connected(Result<Option<Session>, &'static str>),
    Lists(
        String,
        Result<Vec<(String, BrowseTarget)>, crate::core::ytm::model::YtmShelfStatus>,
    ),
    Edited(Mutation, EditResult),
}

#[derive(Default)]
pub struct AccountState {
    pub session: Session,
    pub dialog: Option<Dialog>,
    pub status: Option<&'static str>,
    pub collection_focus: usize,
    directory: Option<PathBuf>,
    job: Option<(u64, Receiver<AccountEvent>)>,
    login_cancel: Option<Arc<AtomicBool>>,
    pending_edit: Option<Mutation>,
    uncertain: Vec<(Mutation, HashSet<String>)>,
}

impl AccountState {
    pub fn pending(&self) -> bool {
        self.job.is_some()
    }

    pub fn pending_for(&self, item: &YtmItem) -> bool {
        let YtmItem::Track {
            video_id,
            occurrence,
            ..
        } = item
        else {
            return false;
        };
        match &self.pending_edit {
            Some(
                Mutation::Add {
                    video_id: pending, ..
                }
                | Mutation::Rate {
                    video_id: pending, ..
                },
            ) => pending == video_id,
            Some(Mutation::Remove {
                occurrence: pending,
                ..
            }) => Some(pending) == occurrence.as_ref(),
            _ => false,
        }
    }

    fn store(&self) -> Option<SecretStore> {
        self.directory.as_deref().map(SecretStore::new)
    }
}

impl Drop for AccountState {
    fn drop(&mut self) {
        self.session.cancel();
        if let Some(cancel) = &self.login_cancel {
            cancel.store(true, Ordering::Release);
        }
    }
}

impl App {
    pub(super) fn restore_ytm_account(&mut self) {
        let dir = crate::config::app_data_dir();
        self.ytm.account.directory = Some(dir.clone());
        if cfg!(windows) || self.config.ytm_save_session {
            self.start_ytm_login(Login::Restore(dir), false);
        }
    }

    pub fn ytm_account_action(&mut self, action: AccountAction) {
        if action == AccountAction::Logout {
            self.ytm_logout();
            return;
        }
        if action == AccountAction::Save {
            self.config.ytm_save_session = !self.config.ytm_save_session;
            self.persist_config();
            self.save_ytm_session();
            return;
        }
        if self.ytm.account.pending() {
            return;
        }
        let form = match action {
            AccountAction::Device => {
                if let Some(StoredSession::OAuth {
                    credentials,
                    tokens,
                }) = self.ytm.account.session.stored()
                {
                    let mut form = Form::new(
                        FormKind::OAuth,
                        &[&credentials.client_id, &credentials.client_secret],
                    );
                    form.choice = usize::from(!tokens.writable());
                    form
                } else {
                    Form::new(FormKind::OAuth, &["", ""])
                }
            }
            AccountAction::BrowserCookies => Form::new(FormKind::Browser, &["", "0"]),
            AccountAction::CookieFile => Form::new(FormKind::File, &["", "0"]),
            _ => return,
        };
        self.ytm.account.status = None;
        self.ytm.account.dialog = Some(Dialog::Edit(form));
        self.hitboxes.invalidate();
    }

    fn save_ytm_session(&mut self) {
        let account = &mut self.ytm.account;
        if let Some(store) = account.store() {
            let result = if let Some(session) = account.session.stored() {
                store.save(&session, self.config.ytm_save_session)
            } else if !self.config.ytm_save_session {
                store.clear()
            } else {
                Ok(())
            };
            if result.is_err() {
                account.status = Some("Не удалось обновить сохранённую сессию");
            }
        }
    }

    fn start_ytm_login(&mut self, login: Login, show: bool) {
        let cancel = Arc::new(AtomicBool::new(false));
        let in_worker = cancel.clone();
        let started = self.start_ytm_account_job(move |agent, tx| {
            let result = login.connect(&agent, in_worker, &tx);
            let _ = tx.send(AccountEvent::Connected(result));
        });
        if started {
            self.ytm.account.login_cancel = Some(cancel);
            if show {
                self.ytm.account.dialog = Some(Dialog::Waiting { code: None });
            }
        }
    }

    fn start_ytm_account_job(
        &mut self,
        job: impl FnOnce(ureq::Agent, Sender<AccountEvent>) + Send + 'static,
    ) -> bool {
        if self.ytm.account.pending() {
            return false;
        }
        let (tx, rx) = unbounded();
        if std::thread::Builder::new()
            .name("ytm-account".into())
            .spawn(move || job(innertube::agent(), tx))
            .is_err()
        {
            self.ytm.account.status = Some("Не удалось запустить запрос YouTube");
            return false;
        }
        self.ytm.account.status = None;
        self.ytm.account.job = Some((self.ytm.session_generation, rx));
        self.hitboxes.invalidate();
        true
    }

    fn replace_ytm_session(&mut self, session: Session) {
        let was_signed_in = matches!(self.ytm.account.session, Session::SignedIn(_));
        self.ytm.account.session.cancel();
        self.ytm.account.session = session;
        self.ytm.account.uncertain.clear();
        self.ytm.account.pending_edit = None;
        self.ytm.account.dialog = None;
        self.reset_ytm_for_account(was_signed_in);
    }

    fn ytm_logout(&mut self) {
        self.cancel_ytm_dialog();
        self.ytm.account.job = None;
        if let Some(cancel) = self.ytm.account.login_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.replace_ytm_session(Session::Guest);
        self.ytm.account.status = match self.ytm.account.store().map(|store| store.clear()) {
            Some(Err(_)) => Some("Сессия завершена. Повторный выход попробует удалить её файл"),
            _ => Some("Сессия завершена"),
        };
    }

    pub fn cancel_ytm_dialog(&mut self) {
        if matches!(self.ytm.account.dialog, Some(Dialog::Waiting { .. }))
            && let Some(cancel) = self.ytm.account.login_cancel.take()
        {
            cancel.store(true, Ordering::Release);
            self.ytm.account.job = None;
            self.ytm.account.status = Some("Вход отменён");
        }
        self.ytm.account.dialog = None;
        self.hitboxes.invalidate();
    }

    pub fn open_ytm_collections(&mut self) {
        self.ytm.account.collection_focus = 0;
        self.ytm.account.dialog = Some(Dialog::Collections);
        self.search_focused = false;
        self.hitboxes.invalidate();
    }

    pub fn ytm_collection_action(&mut self, action: CollectionAction) {
        self.cancel_ytm_dialog();
        match action {
            CollectionAction::Library => return self.ytm_section(BrowseTarget::Library),
            CollectionAction::Likes => return self.ytm_section(BrowseTarget::Likes),
            _ => {}
        }
        if self.ytm.account.pending() || !self.ytm.account.session.writable() {
            return;
        }
        if action == CollectionAction::Create {
            self.ytm.account.dialog = Some(Dialog::Edit(Form::new(FormKind::Create, &[""])));
            return;
        }
        let Some(YtmItem::Track {
            video_id,
            occurrence,
            ..
        }) = self.ytm.selected().cloned()
        else {
            self.set_status("Выбери трек");
            return;
        };
        match action {
            CollectionAction::Add => {
                let session = self.ytm.account.session.clone();
                self.start_ytm_account_job(move |agent, tx| {
                    let lists = session.playlists(&agent);
                    let _ = tx.send(AccountEvent::Lists(video_id, lists));
                });
            }
            CollectionAction::Remove => {
                if let Some(occurrence) = occurrence {
                    self.start_ytm_edit(Mutation::Remove {
                        playlist: self.ytm.current.target.clone(),
                        video_id,
                        occurrence,
                    });
                } else {
                    self.set_status("Открой плейлист с редактируемыми записями");
                }
            }
            CollectionAction::Like | CollectionAction::Unlike => {
                self.start_ytm_edit(Mutation::Rate {
                    video_id,
                    liked: action == CollectionAction::Like,
                })
            }
            _ => {}
        }
    }

    pub fn submit_ytm_dialog(&mut self) {
        match self.ytm.account.dialog.take() {
            Some(Dialog::Choose {
                video_id,
                lists,
                selected,
            }) => {
                if let Some((_, playlist)) = lists.into_iter().nth(selected) {
                    self.start_ytm_edit(Mutation::Add { playlist, video_id });
                }
            }
            Some(Dialog::Edit(form)) => {
                let field = |i: usize| form.fields[i].as_str().trim();
                let invalid = |app: &mut App, form, message| {
                    app.ytm.account.status = Some(message);
                    app.ytm.account.dialog = Some(Dialog::Edit(form));
                };
                match form.kind {
                    FormKind::OAuth if !field(0).is_empty() && !field(1).is_empty() => self
                        .start_ytm_login(
                            Login::OAuth(
                                Credentials {
                                    client_id: field(0).into(),
                                    client_secret: field(1).into(),
                                },
                                form.choice == 0,
                            ),
                            true,
                        ),
                    FormKind::OAuth => invalid(self, form, "Введи Client ID и Client secret"),
                    FormKind::Create
                        if !field(0).is_empty()
                            && field(0).chars().count() <= 150
                            && !field(0).contains(['<', '>']) =>
                    {
                        self.start_ytm_edit(Mutation::Create(field(0).into()))
                    }
                    FormKind::Create => {
                        invalid(self, form, "Введи название до 150 символов, без < и >")
                    }
                    FormKind::File | FormKind::Browser => {
                        let Ok(user) = field(1).parse::<u16>() else {
                            return invalid(self, form, "Укажи номер аккаунта, по умолчанию 0");
                        };
                        let login = if matches!(form.kind, FormKind::Browser) {
                            Login::Browser(Browser::ALL[form.choice], field(0).into(), user)
                        } else {
                            let path = form.fields[0].path_on_submit();
                            if path.is_empty() {
                                return invalid(self, form, "Укажи путь к cookies.txt");
                            }
                            Login::File(crate::config::expand_user_path(path), user)
                        };
                        self.start_ytm_login(login, true);
                    }
                }
            }
            other => self.ytm.account.dialog = other,
        }
        self.hitboxes.invalidate();
    }

    fn start_ytm_edit(&mut self, action: Mutation) {
        let session = self.ytm.account.session.clone();
        let previous = self
            .ytm
            .account
            .uncertain
            .iter()
            .find(|(pending, _)| pending == &action)
            .map(|(_, snapshot)| snapshot.clone());
        let mutation = action.clone();
        if self.start_ytm_account_job(move |agent, tx| {
            let result = session.edit(&agent, &mutation, previous);
            let _ = tx.send(AccountEvent::Edited(mutation, result));
        }) {
            self.ytm.account.pending_edit = Some(action);
        }
    }

    pub(super) fn handle_ytm_account(&mut self) {
        if self.ytm.account.session.take_secret_update() {
            self.save_ytm_session();
        }
        loop {
            let Some((generation, rx)) = &self.ytm.account.job else {
                return;
            };
            let generation = *generation;
            let event = match rx.try_recv() {
                Ok(event) => event,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.ytm.account.job = None;
                    self.ytm.account.login_cancel = None;
                    self.ytm.account.pending_edit = None;
                    self.ytm.account.status = Some("Запрос аккаунта завершился без ответа");
                    return;
                }
            };
            if generation != self.ytm.session_generation {
                self.ytm.account.job = None;
                return;
            }
            if let AccountEvent::Code(code) = event {
                self.ytm.account.dialog = Some(Dialog::Waiting { code: Some(code) });
                continue;
            }
            self.ytm.account.job = None;
            self.ytm.account.login_cancel = None;
            self.ytm.account.pending_edit = None;
            match event {
                AccountEvent::Connected(result) => {
                    self.ytm.account.dialog = None;
                    match result {
                        Ok(Some(session)) => {
                            self.replace_ytm_session(session);
                            self.ytm.account.status = Some("Аккаунт подключён");
                            self.ytm.account.session.take_secret_update();
                            self.save_ytm_session();
                        }
                        Ok(None) => {}
                        Err(message) => self.ytm.account.status = Some(message),
                    }
                }
                AccountEvent::Lists(video_id, Ok(lists)) if !lists.is_empty() => {
                    self.ytm.account.dialog = Some(Dialog::Choose {
                        video_id,
                        lists,
                        selected: 0,
                    });
                }
                AccountEvent::Lists(_, _) => {
                    self.set_status("Не удалось выбрать плейлист. Проверь библиотеку")
                }
                AccountEvent::Edited(action, result) => {
                    self.ytm.account.uncertain.retain(|(old, _)| old != &action);
                    let message = match result {
                        EditResult::Confirmed => {
                            if let Mutation::Rate {
                                ref video_id,
                                liked,
                            } = action
                            {
                                if liked {
                                    self.ytm_liked_ids.insert(video_id.clone());
                                } else {
                                    self.ytm_liked_ids.remove(video_id);
                                }
                            }
                            self.refresh_ytm_after_edit(&action);
                            match action {
                                Mutation::Rate { liked: true, .. } => "Добавлено в любимые ♥",
                                Mutation::Rate { liked: false, .. } => "Лайк снят",
                                _ => "Изменение подтверждено",
                            }
                        }
                        EditResult::Uncertain(before) => {
                            self.ytm.account.uncertain.push((action, before));
                            "Ответ не подтверждён. Повтор проверит коллекцию без записи"
                        }
                        EditResult::Failed(status) => {
                            self.set_status(status.message().unwrap_or("Изменение не выполнено"));
                            continue;
                        }
                    };
                    self.set_status(message);
                }
                AccountEvent::Code(_) => unreachable!(),
            }
            self.hitboxes.invalidate();
        }
    }

    pub fn current_ytm_video_id(&self) -> Option<String> {
        if let Some(entry) = self.queue.current()
            && let crate::core::queue::QueueSource::Ytm(item) = &entry.source
        {
            return Some(item.id.clone());
        }
        if self.showing_ytm()
            && let Some(YtmItem::Track { video_id, .. }) = self.ytm.selected()
        {
            return Some(video_id.clone());
        }
        None
    }

    pub fn is_current_ytm_liked(&self) -> bool {
        self.current_ytm_video_id()
            .is_some_and(|id| self.ytm_liked_ids.contains(&id))
    }

    pub fn toggle_like_current_ytm(&mut self) {
        let Some(video_id) = self.current_ytm_video_id() else {
            self.set_status("Лайки доступны для треков YouTube Music");
            return;
        };
        if !self.ytm.account.session.writable() {
            self.set_status("Войди в аккаунт YouTube Music в настройках (o)");
            return;
        }
        if self.ytm.account.pending() {
            return;
        }
        let liked = !self.ytm_liked_ids.contains(&video_id);
        self.start_ytm_edit(Mutation::Rate { video_id, liked });
        self.set_status(if liked {
            "Ставлю лайк…"
        } else {
            "Снимаю лайк…"
        });
    }

    pub fn add_current_ytm_to_playlist(&mut self) {
        let Some(video_id) = self.current_ytm_video_id() else {
            self.set_status("Добавление в плейлист доступно для треков YouTube Music");
            return;
        };
        if !self.ytm.account.session.writable() {
            self.set_status("Войди в аккаунт YouTube Music в настройках (o)");
            return;
        }
        if self.ytm.account.pending() {
            return;
        }
        let session = self.ytm.account.session.clone();
        self.start_ytm_account_job(move |agent, tx| {
            let lists = session.playlists(&agent);
            let _ = tx.send(AccountEvent::Lists(video_id, lists));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::core::queue::ytm_track_id;
    use crate::core::types::SourceTab;
    use crate::core::ytm::model::{Continuation, YtmPage, YtmShelf, track};
    use crate::core::ytm::worker::CatalogResponse;
    use crossbeam_channel::bounded;

    fn page(ids: &[&str], token: Option<&str>) -> YtmPage {
        YtmPage {
            shelves: vec![YtmShelf {
                title: "fixture".into(),
                items: ids
                    .iter()
                    .map(|id| track(id, (*id).into(), "fixture".into(), None, None, None))
                    .collect(),
                continuation: token.map(|token| Continuation(token.into())),
            }],
            ..YtmPage::default()
        }
    }

    #[test]
    fn logout_rejects_old_account_pages_and_mix_continuations_across_two_logins() {
        let (mut app, _, _) = App::for_test(AppConfig::default());
        let (catalog, requests) = bounded(12);
        let (resolver, _resolve) = bounded(8);
        let (prefetch, _prefetch) = bounded(8);
        app.catalog_tx = catalog;
        app.resolve_tx = resolver;
        app.prefetch_tx = prefetch;
        app.active_tab = SourceTab::YouTube;

        let alice = Session::fixture_cookies("Alice");
        app.replace_ytm_session(alice.clone());
        let old_home = requests.try_recv().unwrap();
        app.ytm_play_wave();
        let initial_mix = requests.try_recv().unwrap();
        assert_eq!(initial_mix.key.target, BrowseTarget::Wave);
        assert!(initial_mix.session.cookies().is_some());
        app.handle_catalog(CatalogResponse {
            key: initial_mix.key,
            result: Ok(page(&["SampleID001", "SampleID002"], Some("alice-next"))),
        });
        let old_next = requests.try_recv().unwrap();
        assert_eq!(
            old_next.continuation,
            Some(Continuation("alice-next".into()))
        );
        app.ytm_account_action(AccountAction::Logout);
        assert!(!alice.active());
        assert!(app.queue.track_ids().is_empty());
        let guest_home = requests.try_recv().unwrap();
        assert!(guest_home.session.cookies().is_none());

        app.replace_ytm_session(Session::fixture_cookies("Bob"));
        let new_home = requests.try_recv().unwrap();
        assert!(old_home.key.session_generation < guest_home.key.session_generation);
        assert!(guest_home.key.session_generation < new_home.key.session_generation);
        for stale in [old_home, old_next, guest_home] {
            app.handle_catalog(CatalogResponse {
                key: stale.key,
                result: Ok(page(&["SampleID001"], None)),
            });
        }
        assert!(app.ytm.current.page.shelves.is_empty());
        app.ytm_play_wave();
        let initial_mix = requests.try_recv().unwrap();
        app.handle_catalog(CatalogResponse {
            key: initial_mix.key,
            result: Ok(page(&["SampleID001", "SampleID002"], Some("bob-next"))),
        });
        let new_next = requests.try_recv().unwrap();
        app.next_track();
        assert_eq!(
            app.queue.current().unwrap().track_id,
            ytm_track_id("SampleID002")
        );
        app.handle_catalog(CatalogResponse {
            key: new_next.key,
            result: Ok(page(&["SampleID002", "SampleID003", "SampleID003"], None)),
        });
        assert_eq!(
            app.queue.track_ids(),
            [
                ytm_track_id("SampleID001"),
                ytm_track_id("SampleID002"),
                ytm_track_id("SampleID003")
            ]
        );
        assert!(app.queue.continuation.is_none());
    }
}
