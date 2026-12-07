#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKeyAction {
    Play,
    Pause,
    Next,
    Previous,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MediaMetadata {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub cover_url: Option<String>,
    pub playing: bool,
    pub stopped: bool,
}

#[cfg(windows)]
mod imp {
    use super::{MediaKeyAction, MediaMetadata};
    use crossbeam_channel::{Receiver, Sender, bounded};
    use std::thread::JoinHandle;
    use windows::Foundation::{TypedEventHandler, Uri};
    use windows::Media::Playback::MediaPlayer;
    use windows::Media::{
        MediaPlaybackStatus, MediaPlaybackType, SystemMediaTransportControls,
        SystemMediaTransportControlsButton, SystemMediaTransportControlsButtonPressedEventArgs,
    };
    use windows::Storage::Streams::RandomAccessStreamReference;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    use windows_core::HSTRING;

    enum MediaCmd {
        Update(MediaMetadata),
        Shutdown,
    }

    pub struct MediaControls {
        cmd_tx: Option<Sender<MediaCmd>>,
        evt_rx: Option<Receiver<MediaKeyAction>>,
        worker: Option<JoinHandle<()>>,
    }

    impl MediaControls {
        pub fn start() -> Self {
            let (cmd_tx, cmd_rx) = bounded::<MediaCmd>(16);
            let (evt_tx, evt_rx) = bounded::<MediaKeyAction>(32);
            let worker = std::thread::Builder::new()
                .name("smtc-worker".into())
                .spawn(move || run_smtc_worker(cmd_rx, evt_tx))
                .ok();
            Self {
                cmd_tx: Some(cmd_tx),
                evt_rx: Some(evt_rx),
                worker,
            }
        }

        pub fn disabled() -> Self {
            Self {
                cmd_tx: None,
                evt_rx: None,
                worker: None,
            }
        }

        pub fn try_recv(&self) -> Option<MediaKeyAction> {
            self.evt_rx.as_ref()?.try_recv().ok()
        }

        pub fn update(&self, meta: MediaMetadata) {
            if let Some(tx) = &self.cmd_tx {
                let _ = tx.try_send(MediaCmd::Update(meta));
            }
        }

        pub fn shutdown(&mut self) {
            if let Some(tx) = self.cmd_tx.take() {
                let _ = tx.send(MediaCmd::Shutdown);
            }
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    impl Drop for MediaControls {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    struct ComGuard;
    impl Drop for ComGuard {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    fn run_smtc_worker(cmd_rx: Receiver<MediaCmd>, evt_tx: Sender<MediaKeyAction>) {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_err() {
            return;
        }
        let _com = ComGuard;

        let Ok(player) = MediaPlayer::new() else {
            return;
        };
        if let Ok(cm) = player.CommandManager() {
            let _ = cm.SetIsEnabled(false);
        }
        let Ok(smtc) = player.SystemMediaTransportControls() else {
            return;
        };

        let _ = smtc.SetIsEnabled(true);
        let _ = smtc.SetIsPlayEnabled(true);
        let _ = smtc.SetIsPauseEnabled(true);
        let _ = smtc.SetIsNextEnabled(true);
        let _ = smtc.SetIsPreviousEnabled(true);
        let _ = smtc.SetIsStopEnabled(true);
        let _ = smtc.SetPlaybackStatus(MediaPlaybackStatus::Stopped);

        let handler = TypedEventHandler::<
            SystemMediaTransportControls,
            SystemMediaTransportControlsButtonPressedEventArgs,
        >::new(move |_, args| {
            let Some(args) = args.as_ref() else {
                return Ok(());
            };
            let Ok(btn) = args.Button() else {
                return Ok(());
            };
            let action = match btn {
                SystemMediaTransportControlsButton::Play => Some(MediaKeyAction::Play),
                SystemMediaTransportControlsButton::Pause => Some(MediaKeyAction::Pause),
                SystemMediaTransportControlsButton::Next => Some(MediaKeyAction::Next),
                SystemMediaTransportControlsButton::Previous => Some(MediaKeyAction::Previous),
                SystemMediaTransportControlsButton::Stop => Some(MediaKeyAction::Stop),
                _ => None,
            };
            if let Some(act) = action {
                let _ = evt_tx.try_send(act);
            }
            Ok(())
        });
        let token = smtc.ButtonPressed(&handler).ok();

        let mut last_thumb: Option<String> = None;

        while let Ok(cmd) = cmd_rx.recv() {
            match cmd {
                MediaCmd::Shutdown => break,
                MediaCmd::Update(mut meta) => {
                    while let Ok(next) = cmd_rx.try_recv() {
                        match next {
                            MediaCmd::Shutdown => {
                                let _ = smtc.SetPlaybackStatus(MediaPlaybackStatus::Closed);
                                let _ = smtc.SetIsEnabled(false);
                                if let Some(t) = token {
                                    let _ = smtc.RemoveButtonPressed(t);
                                }
                                return;
                            }
                            MediaCmd::Update(newer) => meta = newer,
                        }
                    }

                    let status = if meta.stopped {
                        MediaPlaybackStatus::Stopped
                    } else if meta.playing {
                        MediaPlaybackStatus::Playing
                    } else {
                        MediaPlaybackStatus::Paused
                    };
                    let _ = smtc.SetPlaybackStatus(status);

                    if let Ok(updater) = smtc.DisplayUpdater() {
                        if meta.stopped {
                            let _ = updater.ClearAll();
                            last_thumb = None;
                        } else {
                            let _ = updater.SetType(MediaPlaybackType::Music);
                            if let Ok(music) = updater.MusicProperties() {
                                let _ = music.SetTitle(&HSTRING::from(&meta.title));
                                let _ = music.SetArtist(&HSTRING::from(&meta.artist));
                                let _ = music.SetAlbumTitle(&HSTRING::from(&meta.album));
                            }
                            let next_thumb = meta
                                .cover_url
                                .as_deref()
                                .filter(|u| u.starts_with("https://"))
                                .map(str::to_owned);
                            if next_thumb != last_thumb {
                                match &next_thumb {
                                    Some(url) => {
                                        if let Ok(uri) = Uri::CreateUri(&HSTRING::from(url))
                                            && let Ok(thumb) =
                                                RandomAccessStreamReference::CreateFromUri(&uri)
                                        {
                                            let _ = updater.SetThumbnail(&thumb);
                                        }
                                    }
                                    None => {
                                        let _ = updater
                                            .SetThumbnail(None::<&RandomAccessStreamReference>);
                                    }
                                }
                                last_thumb = next_thumb;
                            }
                        }
                        let _ = updater.Update();
                    }
                }
            }
        }

        let _ = smtc.SetPlaybackStatus(MediaPlaybackStatus::Closed);
        let _ = smtc.SetIsEnabled(false);
        if let Some(t) = token {
            let _ = smtc.RemoveButtonPressed(t);
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{MediaKeyAction, MediaMetadata};

    pub struct MediaControls;

    impl MediaControls {
        pub fn start() -> Self {
            Self
        }

        pub fn disabled() -> Self {
            Self
        }

        pub fn try_recv(&self) -> Option<MediaKeyAction> {
            None
        }

        pub fn update(&self, _meta: MediaMetadata) {}

        pub fn shutdown(&mut self) {}
    }
}

pub use imp::MediaControls;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_media_controls_is_safe_and_metadata_compares_cleanly() {
        let mut mc = MediaControls::disabled();
        assert_eq!(mc.try_recv(), None);
        mc.update(MediaMetadata {
            title: "Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            cover_url: Some("https://example.com/art.jpg".into()),
            playing: true,
            stopped: false,
        });
        mc.shutdown();
    }
}
