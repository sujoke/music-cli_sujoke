use super::cookies::{CookieJar, ORIGIN, unix_time};
use super::data_api::{ApiError, decode};
use super::model::{BrowseTarget, Continuation, Mutation, Occurrence, YtmPage, YtmShelfStatus};
use serde_json::{Value, json};
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

const MAX_RESPONSE: u64 = 8 * 1024 * 1024;
const CALL_RETRY_DELAYS_MS: [u64; 3] = [150, 350, 700];

#[derive(Debug, Default)]
pub struct RotatingResolver {
    inner: DefaultResolver,
    cursor: AtomicUsize,
}

impl Resolver for RotatingResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let mut addrs = self.inner.resolve(uri, config, timeout)?;
        let len = addrs.len();
        if len > 1 {
            let shift = self.cursor.fetch_add(1, Ordering::Relaxed) % len;
            addrs.rotate_left(shift);
        }
        Ok(addrs)
    }
}

pub fn build_agent(config: ureq::config::Config) -> ureq::Agent {
    ureq::Agent::with_parts(
        config,
        DefaultConnector::default(),
        RotatingResolver::default(),
    )
}

pub fn is_retryable_error(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::StatusCode(code) => *code == 429 || (500..=599).contains(code),
        _ => true,
    }
}

pub fn agent() -> ureq::Agent {
    build_agent(
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_recv_response(Some(Duration::from_secs(10)))
            .timeout_recv_body(Some(Duration::from_secs(15)))
            .timeout_global(Some(Duration::from_secs(20)))
            .max_redirects(0)
            .user_agent("Mozilla/5.0")
            .build(),
    )
}

pub struct MusicApi<'a> {
    agent: &'a ureq::Agent,
    cookies: Option<&'a CookieJar>,
    cancelled: &'a AtomicBool,
    base: &'a str,
}

impl<'a> MusicApi<'a> {
    pub fn new(
        agent: &'a ureq::Agent,
        cookies: Option<&'a CookieJar>,
        cancelled: &'a AtomicBool,
    ) -> Self {
        Self {
            agent,
            cookies,
            cancelled,
            base: ORIGIN,
        }
    }

    pub fn page(
        &self,
        target: &BrowseTarget,
        token: Option<&Continuation>,
    ) -> Result<YtmPage, YtmShelfStatus> {
        let (endpoint, mut payload) = match target {
            BrowseTarget::Home => ("browse", json!({"browseId": "FEmusic_home"})),
            BrowseTarget::Explore => ("browse", json!({"browseId": "FEmusic_explore"})),
            BrowseTarget::Browse { id, params } => {
                let mut payload = json!({"browseId": id});
                if let Some(params) = params {
                    payload["params"] = json!(params);
                }
                ("browse", payload)
            }
            BrowseTarget::Playlist(id) => ("browse", json!({"browseId": format!("VL{id}")})),
            BrowseTarget::Search(query) => ("search", json!({"query": query})),
            BrowseTarget::Video(id) => {
                return Ok(YtmPage {
                    title: "Прямая ссылка".into(),
                    shelves: vec![super::model::YtmShelf {
                        title: "Видео".into(),
                        items: vec![super::model::track(
                            id,
                            format!("YouTube · {id}"),
                            "YouTube Music".into(),
                            None,
                            None,
                            None,
                        )],
                        continuation: None,
                    }],
                    ..YtmPage::default()
                });
            }
            BrowseTarget::Watch {
                video_id,
                playlist_id,
                params,
            } => {
                let mut payload = json!({"videoId": video_id, "isAudioOnly": true,
                "tunerSettingValue": "AUTOMIX_SETTING_NORMAL"});
                if let Some(id) = playlist_id {
                    payload["playlistId"] = json!(id);
                }
                if let Some(params) = params {
                    payload["params"] = json!(params);
                }
                ("next", payload)
            }
            BrowseTarget::Library if self.cookies.is_some() => {
                ("browse", json!({"browseId": "FEmusic_liked_playlists"}))
            }
            BrowseTarget::Likes if self.cookies.is_some() => {
                ("browse", json!({"browseId": "VLLM"}))
            }
            BrowseTarget::Wave if self.cookies.is_some() => (
                "next",
                json!({"playlistId": "RDTMAK5uy_kset8DisdE7LSD4TNjEVvrKRTmG7a56sY",
                "isAudioOnly": true, "enablePersistentPlaylistPanel": true,
                "tunerSettingValue": "AUTOMIX_SETTING_NORMAL"}),
            ),
            _ => return Err(YtmShelfStatus::AccessDenied),
        };
        if token.is_some() {
            payload = json!({});
        }
        let root = self
            .call(endpoint, payload, token, true)
            .map_err(ApiError::status)?;
        let mut page = super::parse::page(endpoint, &root)?;
        if *target == BrowseTarget::Library {
            page.title = "Плейлисты YouTube Music".into();
        } else if *target == BrowseTarget::Likes {
            page.title = "Понравившаяся музыка YouTube Music".into();
        }
        Ok(page)
    }

    fn sleep_cancellable(&self, total_ms: u64) -> bool {
        sleep_until_cancelled(total_ms, || self.cancelled.load(Ordering::Acquire))
    }

    fn call(
        &self,
        endpoint: &str,
        mut payload: Value,
        token: Option<&Continuation>,
        retry_transport: bool,
    ) -> Result<Value, ApiError> {
        let version = "1.20261125.01.00";
        payload["context"] = json!({"client": {"clientName": "WEB_REMIX",
            "clientVersion": version, "hl": "en"}});
        let path = format!("/youtubei/v1/{endpoint}");
        let url = format!("{}{path}?prettyPrint=false", self.base);
        let max_attempts = if retry_transport {
            CALL_RETRY_DELAYS_MS.len() + 1
        } else {
            1
        };
        for attempt in 0..max_attempts {
            if self.cancelled.load(Ordering::Acquire) {
                return Err(ApiError::Cancelled);
            }
            let mut request = self
                .agent
                .post(&url)
                .header("Origin", ORIGIN)
                .header("X-YouTube-Client-Name", "67")
                .header("X-YouTube-Client-Version", version);
            if attempt > 0 {
                request = request.header("Connection", "close");
            }
            if let Some(cookies) = self.cookies {
                let (cookie, authorization, auth_user) = cookies
                    .headers(&path, unix_time())
                    .ok_or(ApiError::Denied)?;
                request = request
                    .header("Cookie", cookie)
                    .header("Authorization", authorization)
                    .header("X-Goog-AuthUser", auth_user)
                    .header("X-Origin", ORIGIN);
            }
            if let Some(token) = token {
                request = request
                    .query("continuation", &token.0)
                    .query("ctoken", &token.0);
            }
            let raw = request.send_json(&payload);
            if retry_transport
                && matches!(&raw, Err(err) if is_retryable_error(err))
                && attempt + 1 < max_attempts
            {
                if !self.sleep_cancellable(CALL_RETRY_DELAYS_MS[attempt]) {
                    return Err(ApiError::Cancelled);
                }
                continue;
            }
            match decode(raw) {
                Ok(value) => return Ok(value),
                Err(ApiError::Uncertain) if retry_transport && attempt + 1 < max_attempts => {
                    if !self.sleep_cancellable(CALL_RETRY_DELAYS_MS[attempt]) {
                        return Err(ApiError::Cancelled);
                    }
                }
                Err(err) => return Err(err),
            }
        }
        Err(ApiError::Uncertain)
    }

    pub fn account(&self) -> Result<String, ApiError> {
        fn find(node: &Value) -> Option<String> {
            if let Some(header) = node.get("activeAccountHeaderRenderer") {
                let name = &header["accountName"];
                return name["simpleText"]
                    .as_str()
                    .or_else(|| name["runs"][0]["text"].as_str())
                    .filter(|name| !name.trim().is_empty())
                    .map(str::to_owned);
            }
            if let Some(array) = node.as_array() {
                array.iter().find_map(find)
            } else {
                node.as_object()?.values().find_map(find)
            }
        }
        if self.cookies.is_none() {
            return Err(ApiError::Denied);
        }
        let root = self.call("account/account_menu", json!({}), None, true)?;
        find(&root).ok_or(ApiError::Denied)
    }

    pub fn mutate(&self, action: &Mutation) -> Result<(), ApiError> {
        if self.cookies.is_none() {
            return Err(ApiError::Denied);
        }
        let (endpoint, payload) = match action {
            Mutation::Create(title) => (
                "playlist/create",
                json!({
                    "title": title, "description": "", "privacyStatus": "PRIVATE"
                }),
            ),
            Mutation::Add {
                playlist: BrowseTarget::Playlist(id),
                video_id,
            } => (
                "browse/edit_playlist",
                json!({"playlistId": id, "actions": [{
                    "action": "ACTION_ADD_VIDEO", "addedVideoId": video_id, "dedupeOption": "DEDUPE_OPTION_SKIP"
                }]}),
            ),
            Mutation::Remove {
                playlist: BrowseTarget::Playlist(id),
                video_id,
                occurrence: Occurrence::Music(occurrence),
            } => (
                "browse/edit_playlist",
                json!({"playlistId": id, "actions": [{
                    "action": "ACTION_REMOVE_VIDEO", "removedVideoId": video_id, "setVideoId": occurrence
                }]}),
            ),
            Mutation::Rate { video_id, liked } => (
                if *liked {
                    "like/like"
                } else {
                    "like/removelike"
                },
                json!({"target": {"videoId": video_id}}),
            ),
            _ => return Err(ApiError::Denied),
        };
        let response = self.call(endpoint, payload, None, false)?;
        if response.get("error").is_some() || response["status"] == "STATUS_FAILED" {
            return Err(ApiError::Denied);
        }
        if (endpoint == "playlist/create" && response["playlistId"].is_string())
            || response["status"] == "STATUS_SUCCEEDED"
            || (endpoint.starts_with("like/")
                && (response.is_null()
                    || response.get("actions").is_some()
                    || response.get("responseContext").is_some()))
        {
            Ok(())
        } else {
            Err(ApiError::Uncertain)
        }
    }
}

const PLAYER_RETRY_DELAYS_MS: [u64; 2] = [50, 200];

fn sleep_until_cancelled(total_ms: u64, cancelled: impl Fn() -> bool) -> bool {
    let mut remaining = total_ms;
    while remaining > 0 {
        if cancelled() {
            return false;
        }
        let step = remaining.min(25);
        std::thread::sleep(Duration::from_millis(step));
        remaining -= step;
    }
    !cancelled()
}

#[derive(Debug, Clone, Copy)]
pub struct PlayerClient {
    pub client_name: &'static str,
    pub client_id: &'static str,
    pub client_version: &'static str,
    pub device_make: &'static str,
    pub device_model: &'static str,
    pub os_name: &'static str,
    pub os_version: &'static str,
    pub user_agent: &'static str,
    pub max_attempts: usize,
}

pub const PLAYER_CLIENTS: &[PlayerClient] = &[
    PlayerClient {
        client_name: "IOS_PRODUCER",
        client_id: "92",
        client_version: "0.147.945",
        device_make: "Apple",
        device_model: "iPhone16,2",
        os_name: "iPhone",
        os_version: "18.3.2.22D82",
        user_agent: "com.google.ios.youtubeproducer/0.147.945 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
        max_attempts: 3,
    },
    PlayerClient {
        client_name: "VISIONOS",
        client_id: "101",
        client_version: "1.02",
        device_make: "Apple",
        device_model: "RealityDevice17,1",
        os_name: "visionOS",
        os_version: "26.5.23O471",
        user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
        max_attempts: 2,
    },
];

pub fn player_agent() -> ureq::Agent {
    build_agent(
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(4)))
            .timeout_recv_response(Some(Duration::from_secs(6)))
            .timeout_global(Some(Duration::from_secs(8)))
            .build(),
    )
}

pub struct DirectAudio<'a> {
    pub url: &'a str,
    pub ext: &'static str,
    pub duration_ms: u64,
}

pub fn fetch_player_client(
    agent: &ureq::Agent,
    video_id: &str,
    client: &PlayerClient,
    cancelled: impl Fn() -> bool,
) -> Option<Value> {
    fetch_player_at(
        agent,
        "https://www.youtube.com",
        video_id,
        client,
        cancelled,
    )
}

fn fetch_player_at(
    agent: &ureq::Agent,
    base: &str,
    video_id: &str,
    client: &PlayerClient,
    cancelled: impl Fn() -> bool,
) -> Option<Value> {
    let payload = json!({
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "context": {
            "client": {
                "clientName": client.client_name,
                "clientVersion": client.client_version,
                "deviceMake": client.device_make,
                "deviceModel": client.device_model,
                "userAgent": client.user_agent,
                "osName": client.os_name,
                "osVersion": client.os_version,
                "hl": "en"
            }
        }
    });
    let endpoint = format!("{base}/youtubei/v1/player?prettyPrint=false");
    let max_attempts = client.max_attempts.max(1);
    for attempt in 0..max_attempts {
        if cancelled() {
            return None;
        }
        let mut req = agent
            .post(&endpoint)
            .header("User-Agent", client.user_agent)
            .header("X-YouTube-Client-Name", client.client_id)
            .header("X-YouTube-Client-Version", client.client_version);
        if attempt > 0 {
            req = req.header("Connection", "close");
        }
        match req.send_json(&payload) {
            Ok(mut response) => {
                if let Ok(value) =
                    serde_json::from_reader(response.body_mut().as_reader().take(MAX_RESPONSE))
                {
                    return Some(value);
                }
                return None;
            }
            Err(err) if is_retryable_error(&err) && attempt + 1 < max_attempts => {
                let delay = PLAYER_RETRY_DELAYS_MS
                    .get(attempt)
                    .copied()
                    .unwrap_or(200);
                if !sleep_until_cancelled(delay, &cancelled) {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    None
}

pub fn playability_needs_auth(root: &Value) -> bool {
    if root
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
        != Some("LOGIN_REQUIRED")
    {
        return false;
    }
    let reason = root
        .pointer("/playabilityStatus/reason")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    reason.contains("age") || reason.contains("private") || reason.contains("members")
}

pub fn direct_audio(root: &Value) -> Option<DirectAudio<'_>> {
    if root
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
        != Some("OK")
    {
        return None;
    }
    let positive = |value: &Value| {
        value
            .as_u64()
            .or_else(|| value.as_str()?.parse().ok())
            .filter(|n| *n > 0)
    };
    root.pointer("/streamingData/adaptiveFormats")?
        .as_array()?
        .iter()
        .filter_map(|format| {
            let mime = format["mimeType"].as_str()?;
            let ext = if mime.starts_with("audio/webm;") && mime.contains("opus") {
                "webm"
            } else if mime.starts_with("audio/mp4;") && mime.contains("mp4a") {
                "m4a"
            } else {
                return None;
            };
            let url = format["url"].as_str()?;
            let parsed = url::Url::parse(url).ok()?;
            if parsed.scheme() != "https" || parsed.host_str().is_none() {
                return None;
            }
            positive(&format["contentLength"])?;
            let duration_ms = positive(&format["approxDurationMs"])?;
            let bitrate = positive(&format["bitrate"])?;
            let is_default_track = format
                .get("audioTrack")
                .is_none_or(|track| track["audioIsDefault"].as_bool().unwrap_or(false));
            Some((
                is_default_track,
                bitrate,
                ext == "webm",
                DirectAudio {
                    url,
                    ext,
                    duration_ms,
                },
            ))
        })
        .max_by_key(|(is_default, bitrate, webm, _)| (*is_default, *bitrate, *webm))
        .map(|(_, _, _, audio)| audio)
}

#[cfg(test)]
mod tests {

    #[test]
    fn mixed_search_sends_partial_query_without_type_filter() {
        use crate::core::ytm::test_http::server;

        let (base, worker) = server(1, |_, request| {
            assert_eq!(request.method, "POST");
            assert_eq!(
                request.target.split('?').next(),
                Some("/youtubei/v1/search")
            );
            let body = request.json();
            assert_eq!(body["query"], "night dr");
            assert!(body.get("params").is_none());
            (
                200,
                serde_json::from_str(include_str!(
                    "../../../tests/fixtures/ytm/search_top_result.json"
                ))
                .unwrap(),
            )
        });
        let agent = agent();
        let cancel = AtomicBool::new(false);
        let music = MusicApi {
            agent: &agent,
            cookies: None,
            cancelled: &cancel,
            base: &base,
        };
        let results = music
            .page(&BrowseTarget::Search("night dr".into()), None)
            .unwrap();
        assert_eq!(results.shelves[0].items[0].title(), "Night Drive");
        assert_eq!(results.shelves[1].items[0].title(), "Night Album");
        worker.join().unwrap();
    }

    #[test]
    fn signed_music_session_mutates_exact_entries_and_continues_the_personal_mix() {
        use crate::core::ytm::model::YtmItem;
        use crate::core::ytm::test_http::server;

        let (base, worker) = server(8, |index, request| {
            assert_eq!(request.method, "POST");
            assert_eq!(request.header("Cookie"), Some("SAPISID=fixture"));
            assert!(
                request
                    .header("Authorization")
                    .unwrap()
                    .starts_with("SAPISIDHASH ")
            );
            assert_eq!(request.header("X-Goog-AuthUser"), Some("2"));
            let body = request.json();
            assert_eq!(body["context"]["client"]["clientName"], "WEB_REMIX");
            let endpoint = request.target.split('?').next().unwrap();
            match index {
                0 => {
                    assert_eq!(endpoint, "/youtubei/v1/account/account_menu");
                    (
                        200,
                        json!({"actions": [{"activeAccountHeaderRenderer": {
                            "accountName": {"runs": [{"text": "Fixture Music account"}]}
                        }}]}),
                    )
                }
                1 => {
                    assert_eq!(endpoint, "/youtubei/v1/playlist/create");
                    assert_eq!(body["privacyStatus"], "PRIVATE");
                    (200, json!({"playlistId": "PLanon"}))
                }
                2 => {
                    assert_eq!(endpoint, "/youtubei/v1/browse/edit_playlist");
                    assert_eq!(body["actions"][0]["addedVideoId"], "SampleID001");
                    (200, json!({"status": "STATUS_SUCCEEDED"}))
                }
                3 => {
                    assert_eq!(endpoint, "/youtubei/v1/browse/edit_playlist");
                    assert_eq!(body["actions"].as_array().unwrap().len(), 1);
                    assert_eq!(body["actions"][0]["removedVideoId"], "SampleID001");
                    assert_eq!(body["actions"][0]["setVideoId"], "occurrence_b");
                    (200, json!({"status": "STATUS_SUCCEEDED"}))
                }
                4 | 5 => {
                    assert_eq!(
                        endpoint,
                        if index == 4 {
                            "/youtubei/v1/like/like"
                        } else {
                            "/youtubei/v1/like/removelike"
                        }
                    );
                    assert_eq!(body["target"]["videoId"], "SampleID001");
                    (200, json!({"responseContext": {}}))
                }
                6 => {
                    assert_eq!(endpoint, "/youtubei/v1/next");
                    assert!(body["playlistId"].as_str().unwrap().starts_with("RDTMAK5"));
                    (
                        200,
                        json!({"contents": {"playlistPanelRenderer": {
                            "contents": [{"playlistPanelVideoRenderer": {"title": {"simpleText": "First"}, "videoId": "SampleID001"}}],
                            "continuations": [{"nextRadioContinuationData": {"continuation": "fixture-wave"}}]
                        }}}),
                    )
                }
                7 => {
                    assert_eq!(endpoint, "/youtubei/v1/next");
                    assert_eq!(request.params()["continuation"], "fixture-wave");
                    (
                        200,
                        json!({"continuationContents": {"playlistPanelContinuation": {
                            "contents": [{"playlistPanelVideoRenderer": {"title": {"simpleText": "Second"}, "videoId": "SampleID002"}}]
                        }}}),
                    )
                }
                _ => unreachable!(),
            }
        });
        let agent = agent();
        let jar = CookieJar::fixture();
        let cancel = AtomicBool::new(false);
        let music = MusicApi {
            agent: &agent,
            cookies: Some(&jar),
            cancelled: &cancel,
            base: &base,
        };
        assert_eq!(music.account().unwrap(), "Fixture Music account");
        music
            .mutate(&Mutation::Create("Fixture title".into()))
            .unwrap();
        let playlist = BrowseTarget::Playlist("PLanon".into());
        music
            .mutate(&Mutation::Add {
                playlist: playlist.clone(),
                video_id: "SampleID001".into(),
            })
            .unwrap();
        let fixture = include_str!("../../../tests/fixtures/ytm/playlist.json");
        let page =
            super::super::parse::page("browse", &serde_json::from_str(fixture).unwrap()).unwrap();
        let YtmItem::Track {
            occurrence: Some(occurrence),
            ..
        } = &page.shelves[0].items[1]
        else {
            panic!()
        };
        music
            .mutate(&Mutation::Remove {
                playlist,
                video_id: "SampleID001".into(),
                occurrence: occurrence.clone(),
            })
            .unwrap();
        for liked in [true, false] {
            music
                .mutate(&Mutation::Rate {
                    video_id: "SampleID001".into(),
                    liked,
                })
                .unwrap();
        }
        let first = music.page(&BrowseTarget::Wave, None).unwrap();
        let token = first.shelves[0].continuation.as_ref().unwrap();
        let next = music.page(&BrowseTarget::Wave, Some(token)).unwrap();
        assert_eq!(first.shelves[0].items[0].title(), "First");
        assert_eq!(next.shelves[0].items[0].title(), "Second");
        worker.join().unwrap();
    }

    use super::*;

    #[test]
    fn player_picks_best_playable_direct_audio() {
        let audio = |mime: &str, bitrate: u64, url: &str| {
            json!({
                "mimeType": mime, "bitrate": bitrate, "url": url,
                "contentLength": "4321000", "approxDurationMs": "123456"
            })
        };
        let opus = "audio/webm; codecs=\"opus\"";
        let aac = "audio/mp4; codecs=\"mp4a.40.2\"";
        let mut ciphered = audio(opus, 500, "");
        ciphered.as_object_mut().unwrap().remove("url");
        ciphered["signatureCipher"] = json!("s=cipher&url=https%3A...");
        let mut no_length = audio(opus, 400, "https://example.com/no-length");
        no_length["contentLength"] = json!("0");
        let mut root = json!({
            "playabilityStatus": {"status": "OK"},
            "streamingData": {"adaptiveFormats": [
                ciphered, no_length,
                audio("video/mp4", 900, "https://example.com/video"),
                audio(aac, 160, "https://example.com/aac"),
                audio(opus, 160, "https://example.com/opus"),
                audio(opus, 120, "https://example.com/low"),
            ]}
        });
        let selected = direct_audio(&root).unwrap();
        assert_eq!(
            (selected.url, selected.ext, selected.duration_ms),
            ("https://example.com/opus", "webm", 123456)
        );
        root["streamingData"]["adaptiveFormats"][3]["bitrate"] = json!(192);
        assert_eq!(direct_audio(&root).unwrap().ext, "m4a");
        root["playabilityStatus"]["status"] = json!("LOGIN_REQUIRED");
        assert!(direct_audio(&root).is_none());
    }

    #[test]
    fn player_prefers_default_audio_track_over_higher_bitrate_dub() {
        let root = json!({
            "playabilityStatus": {"status": "OK"},
            "streamingData": {"adaptiveFormats": [
                {
                    "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                    "bitrate": 256_000,
                    "url": "https://example.com/dub",
                    "contentLength": "4321000",
                    "approxDurationMs": "123456",
                    "audioTrack": {"audioIsDefault": false, "displayName": "Spanish (auto-dubbed)"}
                },
                {
                    "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                    "bitrate": 128_000,
                    "url": "https://example.com/original",
                    "contentLength": "3210000",
                    "approxDurationMs": "123456",
                    "audioTrack": {"audioIsDefault": true, "displayName": "English (original)"}
                }
            ]}
        });
        let selected = direct_audio(&root).unwrap();
        assert_eq!(selected.url, "https://example.com/original");
        assert_eq!(selected.ext, "m4a");
    }

    #[test]
    fn fetch_player_at_sends_client_headers_retries_and_honors_cancellation() {
        use crate::core::ytm::test_http::server;

        let client = &PLAYER_CLIENTS[0];
        let (base, worker) = server(2, |index, request| {
            assert_eq!(request.method, "POST");
            assert_eq!(
                request.target,
                "/youtubei/v1/player?prettyPrint=false"
            );
            assert_eq!(request.header("User-Agent"), Some(client.user_agent));
            assert_eq!(
                request.header("X-YouTube-Client-Name"),
                Some(client.client_id)
            );
            assert_eq!(
                request.header("X-YouTube-Client-Version"),
                Some(client.client_version)
            );
            let body = request.json();
            assert_eq!(body["videoId"], "dQw4w9WgXcQ");
            assert_eq!(body["contentCheckOk"], true);
            assert_eq!(body["racyCheckOk"], true);
            assert_eq!(body["context"]["client"]["clientName"], client.client_name);
            if index == 0 {
                assert!(request.header("Connection").is_none());
                (500, json!({"error": "transient"}))
            } else {
                assert_eq!(request.header("Connection"), Some("close"));
                (200, json!({"playabilityStatus": {"status": "OK"}}))
            }
        });
        let p_agent = player_agent();
        let value = fetch_player_at(&p_agent, &base, "dQw4w9WgXcQ", client, || false).unwrap();
        assert_eq!(value["playabilityStatus"]["status"], "OK");
        worker.join().unwrap();

        // Cancellation skips network I/O completely.
        let (unused_base, unused_worker) = server(0, |_, _| unreachable!());
        assert!(fetch_player_at(&p_agent, &unused_base, "dQw4w9WgXcQ", client, || true).is_none());
        unused_worker.join().unwrap();
    }

    #[test]
    fn playability_needs_auth_distinguishes_age_restriction_from_bot_check() {
        assert!(!playability_needs_auth(&json!({
            "playabilityStatus": {"status": "OK"}
        })));
        assert!(!playability_needs_auth(&json!({
            "playabilityStatus": {
                "status": "LOGIN_REQUIRED",
                "reason": "Sign in to confirm you're not a bot"
            }
        })));
        assert!(playability_needs_auth(&json!({
            "playabilityStatus": {
                "status": "LOGIN_REQUIRED",
                "reason": "This video may be inappropriate for some users. Sign in to confirm your age."
            }
        })));
        assert!(playability_needs_auth(&json!({
            "playabilityStatus": {
                "status": "LOGIN_REQUIRED",
                "reason": "This is a private video."
            }
        })));
        assert!(playability_needs_auth(&json!({
            "playabilityStatus": {
                "status": "LOGIN_REQUIRED",
                "reason": "Join this channel to get access to members-only content."
            }
        })));
    }
}
