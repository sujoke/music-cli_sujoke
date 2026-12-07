use crate::config::{app_data_dir, atomic_write};
use crate::core::queue::ResolveKey;
use crate::core::stream::radio::search_radio_stations;
use crate::core::types::{RadioStation, TrackSource, YtTrackItem};
use crate::core::ytm::{innertube, model::valid_video_id, session::Session};
use crossbeam_channel::{Receiver, Sender, bounded};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
pub const YT_DLP_BIN_NAME: &str = "yt-dlp.exe";
#[cfg(not(windows))]
pub const YT_DLP_BIN_NAME: &str = "yt-dlp";

#[cfg(windows)]
const YT_DLP_RELEASE_URL: &str =
    "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe";
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const YT_DLP_RELEASE_URL: &str =
    "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_linux_aarch64";
#[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
const YT_DLP_RELEASE_URL: &str =
    "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_linux";
#[cfg(all(not(windows), not(target_os = "linux")))]
const YT_DLP_RELEASE_URL: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp";

#[derive(Clone)]
pub enum StreamRequest {
    YtDownload {
        item: YtTrackItem,
        dest_dir: PathBuf,
        session: Session,
        generation: u64,
    },
    YtInstallHelper,
    RadioSearch {
        query: String,
    },
}

#[derive(Debug, Clone)]
pub enum StreamResult {
    YtDownload {
        generation: u64,
        result: Result<(String, PathBuf), String>,
    },
    YtHelperInstalled(PathBuf),
    YtHelperFailed(String),
    RadioSearchFailed(String),
    RadioSearchDone(Vec<RadioStation>),
}

pub fn find_yt_dlp() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let local = dir.join(YT_DLP_BIN_NAME);
        if local.is_file() {
            return Some(local);
        }
    }
    let managed = app_data_dir().join("bin").join(YT_DLP_BIN_NAME);
    if managed.is_file() {
        return Some(managed);
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(YT_DLP_BIN_NAME);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

pub fn spawn_stream_worker() -> (Sender<StreamRequest>, Receiver<StreamResult>) {
    let (req_tx, req_rx) = bounded::<StreamRequest>(32);
    let (res_tx, res_rx) = bounded::<StreamResult>(32);

    std::thread::Builder::new()
        .name("stream-worker".into())
        .spawn(move || {
            while let Ok(req) = req_rx.recv() {
                let res = match req {
                    StreamRequest::YtDownload {
                        item,
                        dest_dir,
                        session,
                        generation,
                    } => StreamResult::YtDownload {
                        generation,
                        result: yt_download(&item, &dest_dir, &session),
                    },
                    StreamRequest::YtInstallHelper => install_yt_dlp_helper(),
                    StreamRequest::RadioSearch { query } => match search_radio_stations(&query) {
                        Ok(list) => StreamResult::RadioSearchDone(list),
                        Err(e) => StreamResult::RadioSearchFailed(e),
                    },
                };
                let _ = res_tx.send(res);
            }
        })
        .ok();

    (req_tx, res_rx)
}

pub(crate) fn hidden_cmd(bin: &PathBuf) -> Command {
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

fn is_cancelled(cancel: Option<(&AtomicU64, u64)>) -> bool {
    cancel.is_some_and(|(gen_ref, seq)| gen_ref.load(Ordering::Acquire) != seq)
}

fn run_yt_dlp(
    bin: &PathBuf,
    args: &[&str],
    session: &Session,
    use_cookies: bool,
    cancel: Option<(&AtomicU64, u64)>,
) -> Result<std::process::Output, String> {
    if !session.active() {
        return Err("Сессия YouTube завершена".into());
    }
    if is_cancelled(cancel) {
        return Err("Отменено".into());
    }
    let mut command = hidden_cmd(bin);
    command.args(["--ignore-config", "--no-plugin-dirs"]);
    let cookies = if use_cookies {
        session.cookies().map(|jar| jar.export()).transpose()?
    } else {
        None
    };
    if let Some(cookies) = &cookies {
        command.arg("--cookies").arg(cookies.path());
    }
    if !session.active() {
        return Err("Сессия YouTube завершена".into());
    }
    if is_cancelled(cancel) {
        return Err("Отменено".into());
    }
    command.args(args);
    let output = run_cancellable(&mut command, session, cancel);
    if let Some(cookies) = cookies {
        cookies
            .close()
            .map_err(|_| "Не удалось очистить временные cookies")?;
    }
    let output = output?;
    if output.status.success() {
        return Ok(output);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.lines().any(runtime_warning) {
        Err("Для yt-dlp нужен JS runtime, например Deno".into())
    } else if stderr.contains("Sign in") || stderr.contains("cookies") {
        Err("YouTube требует вход. Подключи действующие cookies в настройках".into())
    } else if let Some(err_line) = stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with("ERROR:") || !line.is_empty())
    {
        let snippet: String = err_line.chars().take(120).collect();
        Err(format!("yt-dlp: {snippet}"))
    } else {
        Err("yt-dlp не получил доступ к аудио".into())
    }
}

fn run_cancellable(
    command: &mut Command,
    session: &Session,
    cancel: Option<(&AtomicU64, u64)>,
) -> Result<Output, &'static str> {
    fn drain(reader: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut reader = reader.take(2 * 1024 * 1024);
            let mut bytes = Vec::new();
            let _ = reader.read_to_end(&mut bytes);
            let _ = std::io::copy(&mut reader.into_inner(), &mut std::io::sink());
            bytes
        })
    }

    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| "Не удалось запустить yt-dlp")?;
    let stdout = drain(child.stdout.take().expect("piped stdout"));
    let stderr = drain(child.stderr.take().expect("piped stderr"));
    let status = loop {
        if !session.active() {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Сессия YouTube завершена");
        }
        if is_cancelled(cancel) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Отменено");
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Не удалось дождаться yt-dlp");
            }
        }
    };
    Ok(Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

#[derive(Debug, Clone)]
pub struct ResolvedSource {
    pub item: YtTrackItem,
    pub source: TrackSource,
    pub duration_ms: Option<u64>,
}

const CACHE_CAPACITY: usize = 256;
const DEFAULT_URL_TTL: Duration = Duration::from_secs(15 * 60);
const URL_MARGIN_SECS: u64 = 60;

#[derive(Default)]
struct ResolvedCache {
    entries: HashMap<String, (ResolvedSource, SystemTime)>,
    generation: u64,
}

impl ResolvedSource {
    fn signed_deadline(&self) -> Option<SystemTime> {
        let TrackSource::HttpVod { url, .. } = &self.source else {
            return None;
        };
        let url = url::Url::parse(url).ok()?;
        let expiry: u64 = url
            .query_pairs()
            .find(|(key, _)| key == "expire")?
            .1
            .parse()
            .ok()?;
        UNIX_EPOCH.checked_add(Duration::from_secs(expiry.saturating_sub(URL_MARGIN_SECS)))
    }

    pub fn url_is_fresh(&self) -> bool {
        self.signed_deadline()
            .is_none_or(|deadline| deadline > SystemTime::now())
    }
}

impl ResolvedCache {
    fn get(&mut self, id: &str, now: SystemTime) -> Option<ResolvedSource> {
        let (resolved, expires_at) = self.entries.get(id)?;
        if *expires_at > now {
            return Some(resolved.clone());
        }
        self.entries.remove(id);
        None
    }

    fn invalidate(&mut self, id: &str) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.remove(id);
    }

    fn insert(&mut self, resolved: &ResolvedSource, now: SystemTime) {
        let deadline = resolved.signed_deadline().unwrap_or(now + DEFAULT_URL_TTL);
        if deadline <= now {
            return;
        }
        if self.entries.len() >= CACHE_CAPACITY
            && !self.entries.contains_key(&resolved.item.id)
            && let Some(id) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, expiry))| expiry)
                .map(|(id, _)| id.clone())
        {
            self.entries.remove(&id);
        }
        self.entries
            .insert(resolved.item.id.clone(), (resolved.clone(), deadline));
    }
}

static RESOLVED_CACHE: LazyLock<Mutex<ResolvedCache>> = LazyLock::new(Mutex::default);

pub fn cached_resolved(id: &str) -> Option<ResolvedSource> {
    RESOLVED_CACHE.lock().unwrap().get(id, SystemTime::now())
}

pub fn invalidate_resolved(id: &str) {
    RESOLVED_CACHE.lock().unwrap().invalidate(id);
}

pub fn clear_resolved_cache() {
    let mut cache = RESOLVED_CACHE.lock().unwrap();
    cache.generation = cache.generation.wrapping_add(1);
    cache.entries.clear();
    crate::core::stream::http_source::clear_prewarm_cache();
}

fn resolve_cached_with_policy(
    cache: &Mutex<ResolvedCache>,
    id: &str,
    force_refresh: bool,
    resolve: impl FnOnce() -> Result<(ResolvedSource, bool), String>,
) -> Result<ResolvedSource, String> {
    let generation = {
        let mut cache = cache.lock().unwrap();
        if force_refresh {
            cache.invalidate(id);
        } else if let Some(resolved) = cache.get(id, SystemTime::now()) {
            return Ok(resolved);
        }
        cache.generation
    };
    let (resolved, cacheable) = resolve()?;
    if cacheable {
        let mut cache = cache.lock().unwrap();
        let now = SystemTime::now();
        if cache.generation == generation && (force_refresh || cache.get(id, now).is_none()) {
            cache.insert(&resolved, now);
        }
    }
    Ok(resolved)
}

#[cfg(test)]
fn resolve_cached(
    cache: &Mutex<ResolvedCache>,
    id: &str,
    force_refresh: bool,
    resolve: impl FnOnce() -> Result<ResolvedSource, String>,
) -> Result<ResolvedSource, String> {
    resolve_cached_with_policy(cache, id, force_refresh, || resolve().map(|r| (r, true)))
}

pub struct ResolveRequest {
    pub key: ResolveKey,
    pub item: YtTrackItem,
    pub force_refresh: bool,
    pub session: Session,
    pub cancel_seq: u64,
}

pub struct ResolveResponse {
    pub key: ResolveKey,
    pub result: Result<ResolvedSource, String>,
}

pub fn spawn_resolver_cancellable(
    name: &str,
    responses: Sender<ResolveResponse>,
    active_gen: Arc<AtomicU64>,
) -> Sender<ResolveRequest> {
    let (tx, rx) = bounded::<ResolveRequest>(8);
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let agent = innertube::player_agent();
            while let Ok(mut request) = rx.recv() {
                // Newer work supersedes pending work in this lane.
                while let Ok(newer) = rx.try_recv() {
                    request = newer;
                }
                if request.cancel_seq != active_gen.load(Ordering::Acquire) {
                    continue;
                }
                let result = if !request.session.active() {
                    Err("Сессия YouTube завершена".into())
                } else {
                    resolve_cached_with_policy(
                        &RESOLVED_CACHE,
                        &request.item.id,
                        request.force_refresh,
                        || {
                            yt_resolve_with_policy(
                                &agent,
                                &request.item,
                                request.force_refresh,
                                &request.session,
                                Some((active_gen.as_ref(), request.cancel_seq)),
                            )
                        },
                    )
                };
                if responses
                    .send(ResolveResponse {
                        key: request.key,
                        result,
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .expect("Не удалось запустить resolver YouTube");
    tx
}

pub fn spawn_prefetch_pool(
    responses: Sender<ResolveResponse>,
    workers: usize,
) -> Sender<ResolveRequest> {
    let (tx, rx) = bounded::<ResolveRequest>(16);
    for idx in 0..workers.max(1) {
        let rx = rx.clone();
        let responses = responses.clone();
        std::thread::Builder::new()
            .name(format!("ytm-prefetch-{idx}"))
            .spawn(move || {
                let agent = innertube::player_agent();
                while let Ok(request) = rx.recv() {
                    let result = if !request.session.active() {
                        Err("Сессия YouTube завершена".into())
                    } else {
                        resolve_cached_with_policy(
                            &RESOLVED_CACHE,
                            &request.item.id,
                            request.force_refresh,
                            || {
                                yt_resolve_with_policy(
                                    &agent,
                                    &request.item,
                                    request.force_refresh,
                                    &request.session,
                                    None,
                                )
                            },
                        )
                    };
                    if let Ok(ref resolved) = result
                        && let TrackSource::HttpVod { url, headers, .. } = &resolved.source
                    {
                        crate::core::stream::http_source::prewarm_url(url, headers);
                    }
                    if responses
                        .send(ResolveResponse {
                            key: request.key,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .expect("Не удалось запустить prefetch YouTube");
    }
    tx
}

pub fn find_js_runtime() -> Option<&'static str> {
    let paths = std::env::var_os("PATH")?;
    let suffix = std::env::consts::EXE_SUFFIX;
    ["deno", "node", "quickjs", "bun"].into_iter().find(|name| {
        let executable = if *name == "quickjs" { "qjs" } else { name };
        std::env::split_paths(&paths).any(|dir| dir.join(format!("{executable}{suffix}")).is_file())
    })
}

fn runtime_warning(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("javascript runtime")
        || lower.contains("js runtime")
        || lower.contains("challenge solving")
}

fn probe_direct_audio(
    agent: &ureq::Agent,
    url: &str,
    user_agent: &str,
    range: &str,
) -> Result<(), ureq::Error> {
    for attempt in 0..2 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(30));
        }
        let mut req = agent
            .get(url)
            .header("User-Agent", user_agent)
            .header("Range", range);
        if attempt > 0 {
            req = req.header("Connection", "close");
        }
        match req.call() {
            Ok(_) => return Ok(()),
            Err(err) if innertube::is_retryable_error(&err) && attempt == 0 => continue,
            Err(err) => return Err(err),
        }
    }
    unreachable!()
}

enum InnerTubeOutcome {
    Resolved(ResolvedSource),
    NeedsAuth,
    Unavailable,
    Cancelled,
}

fn resolve_via_innertube(
    agent: &ureq::Agent,
    item: &YtTrackItem,
    session: &Session,
    cancel: Option<(&AtomicU64, u64)>,
    probe: bool,
) -> InnerTubeOutcome {
    for client in innertube::PLAYER_CLIENTS {
        if is_cancelled(cancel) {
            return InnerTubeOutcome::Cancelled;
        }
        let Some(root) = innertube::fetch_player_client(agent, &item.id, client, || {
            is_cancelled(cancel) || !session.active()
        }) else {
            if is_cancelled(cancel) {
                return InnerTubeOutcome::Cancelled;
            }
            continue;
        };
        if is_cancelled(cancel) {
            return InnerTubeOutcome::Cancelled;
        }
        if let Some(audio) = innertube::direct_audio(&root) {
            let mut updated = item.clone();
            let details = &root["videoDetails"];
            if updated.title.starts_with("YouTube · ")
                && let Some(title) = details["title"].as_str()
            {
                updated.title = title.into();
            }
            if matches!(updated.artist.as_str(), "YouTube" | "YouTube Music")
                && let Some(author) = details["author"].as_str()
            {
                updated.artist = author.replace(" - Topic", "");
            }
            updated.thumbnail = updated.thumbnail.or_else(|| {
                details
                    .pointer("/thumbnail/thumbnails")?
                    .as_array()?
                    .last()?["url"]
                    .as_str()
                    .map(str::to_owned)
            });
            updated.duration_ms = Some(audio.duration_ms);
            let resolved = ResolvedSource {
                source: TrackSource::HttpVod {
                    url: audio.url.into(),
                    ext: audio.ext.into(),
                    headers: vec![("User-Agent".into(), client.user_agent.into())],
                    cover_url: updated.thumbnail.clone(),
                },
                duration_ms: updated.duration_ms,
                item: updated,
            };
            if resolved.url_is_fresh()
                && (!probe
                    || probe_direct_audio(agent, audio.url, client.user_agent, "bytes=0-0").is_ok())
            {
                crate::core::stream::audio_cache::register_url(
                    audio.url,
                    &resolved.item.id,
                    audio.ext,
                );
                return InnerTubeOutcome::Resolved(resolved);
            }
        } else if innertube::playability_needs_auth(&root) {
            return InnerTubeOutcome::NeedsAuth;
        }
    }
    InnerTubeOutcome::Unavailable
}

fn yt_resolve_with_policy(
    agent: &ureq::Agent,
    item: &YtTrackItem,
    force_refresh: bool,
    session: &Session,
    cancel: Option<(&AtomicU64, u64)>,
) -> Result<(ResolvedSource, bool), String> {
    if is_cancelled(cancel) {
        return Err("Отменено".into());
    }
    if !valid_video_id(&item.id) {
        return Err("Некорректный идентификатор видео YouTube".into());
    }
    if force_refresh {
        crate::core::stream::audio_cache::remove(&item.id);
    } else if let Some((cached_url, ext)) = crate::core::stream::audio_cache::lookup(&item.id) {
        return Ok((
            ResolvedSource {
                item: item.clone(),
                source: TrackSource::HttpVod {
                    url: cached_url,
                    ext,
                    headers: Vec::new(),
                    cover_url: item.thumbnail.clone(),
                },
                duration_ms: item.duration_ms,
            },
            true,
        ));
    }
    let helper = find_yt_dlp();
    let mut innertube_needs_auth = false;
    if !force_refresh || helper.is_none() {
        match resolve_via_innertube(agent, item, session, cancel, force_refresh) {
            InnerTubeOutcome::Resolved(resolved) => return Ok((resolved, true)),
            InnerTubeOutcome::Cancelled => return Err("Отменено".into()),
            InnerTubeOutcome::NeedsAuth => innertube_needs_auth = true,
            InnerTubeOutcome::Unavailable => {}
        }
    }

    let Some(bin) = helper else {
        return Err(format!(
            "{YT_DLP_BIN_NAME} не найден. Нажми I во вкладке YouTube, чтобы скачать."
        ));
    };

    let url = format!("https://music.youtube.com/watch?v={}", item.id);
    let mut args = vec![
        "--ignore-config",
        "--no-playlist",
        "--no-warnings",
        "--socket-timeout",
        "10",
        "--retries",
        "3",
        "--fragment-retries",
        "3",
        "--skip-download",
        "-f",
        "bestaudio[ext=webm]/bestaudio[ext=m4a]/bestaudio",
        "--print",
        "%(.{url,ext,http_headers,duration,thumbnail,artist,uploader,title})j",
        url.as_str(),
    ];

    if let Some(runtime) = find_js_runtime() {
        args.splice(0..0, ["--js-runtimes", runtime]);
    }
    let (out, cacheable) = if innertube_needs_auth && session.cookies().is_some() {
        match run_yt_dlp(&bin, &args, session, true, cancel) {
            Ok(out) => (out, false),
            Err(auth_err) => return Err(format!("Аудио трека недоступно. {auth_err}")),
        }
    } else {
        match run_yt_dlp(&bin, &args, session, false, cancel) {
            Ok(out) => (out, true),
            Err(anon_err) => {
                if is_cancelled(cancel) {
                    return Err(anon_err);
                }
                if session.cookies().is_some() {
                    match run_yt_dlp(&bin, &args, session, true, cancel) {
                        Ok(out) => (out, false),
                        Err(auth_err) => return Err(format!("Аудио трека недоступно. {auth_err}")),
                    }
                } else {
                    return Err(format!("Аудио трека недоступно. {anon_err}"));
                }
            }
        }
    };

    let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) else {
        return Err("Некорректный JSON от yt-dlp".into());
    };

    let Some(stream_url) = v.get("url").and_then(|s| s.as_str()) else {
        return Err("YouTube не вернул прямую аудиоссылку".into());
    };

    let ext = v
        .get("ext")
        .and_then(|s| s.as_str())
        .unwrap_or("m4a")
        .to_ascii_lowercase();

    let mut headers = Vec::new();
    if let Some(obj) = v.get("http_headers").and_then(|h| h.as_object()) {
        for (k, val) in obj {
            if let Some(vs) = val.as_str() {
                headers.push((k.clone(), vs.to_string()));
            }
        }
    }

    let duration_ms = v
        .get("duration")
        .and_then(|d| d.as_f64())
        .map(|s| (s * 1000.0) as u64)
        .or(item.duration_ms);

    let cover_url = item.thumbnail.clone().or_else(|| {
        v.get("thumbnail")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string())
    });

    let mut updated = item.clone();
    if updated.artist == "YouTube" || updated.artist == "YouTube Music" {
        if let Some(a) = v
            .get("artist")
            .and_then(Value::as_str)
            .or_else(|| v["uploader"].as_str())
        {
            updated.artist = a.replace(" - Topic", "");
        }
    }
    if updated.title.starts_with("YouTube · ")
        && let Some(title) = v["title"].as_str()
    {
        updated.title = title.into();
    }
    updated.duration_ms = duration_ms;
    updated.thumbnail = cover_url.clone();
    crate::core::stream::audio_cache::register_url(stream_url, &updated.id, &ext);

    Ok((
        ResolvedSource {
            item: updated,
            source: TrackSource::HttpVod {
                url: stream_url.to_string(),
                ext,
                headers,
                cover_url,
            },
            duration_ms,
        },
        cacheable,
    ))
}

fn yt_download(
    item: &YtTrackItem,
    dest_dir: &PathBuf,
    session: &Session,
) -> Result<(String, PathBuf), String> {
    let Some(bin) = find_yt_dlp() else {
        return Err(format!("{YT_DLP_BIN_NAME} не найден"));
    };
    let _ = std::fs::create_dir_all(dest_dir);
    let template = dest_dir.join("%(uploader)s - %(title)s.%(ext)s");
    let tpl_str = template.to_string_lossy().to_string();
    if !valid_video_id(&item.id) {
        return Err("Некорректный ID YouTube".into());
    }
    let url = format!("https://music.youtube.com/watch?v={}", item.id);
    let args = [
        "--ignore-config",
        "--no-playlist",
        "--no-overwrites",
        "-f",
        "bestaudio[ext=m4a]/bestaudio[ext=webm]/bestaudio",
        "-o",
        tpl_str.as_str(),
        url.as_str(),
    ];

    run_yt_dlp(&bin, &args, session, session.cookies().is_some(), None)?;
    Ok((item.title.clone(), dest_dir.clone()))
}

fn install_yt_dlp_helper() -> StreamResult {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(90)))
        .user_agent("term-player/0.1")
        .build()
        .new_agent();

    let mut resp = match agent.get(YT_DLP_RELEASE_URL).call() {
        Ok(r) => r,
        Err(e) => {
            return StreamResult::YtHelperFailed(format!(
                "Не удалось скачать {YT_DLP_BIN_NAME}: {e}"
            ));
        }
    };

    let mut bytes = Vec::with_capacity(16 * 1024 * 1024);
    if let Err(e) = resp.body_mut().as_reader().read_to_end(&mut bytes) {
        return StreamResult::YtHelperFailed(format!("Ошибка загрузки {YT_DLP_BIN_NAME}: {e}"));
    }

    let target = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(YT_DLP_BIN_NAME)))
        .filter(|p| atomic_write(p, &bytes).is_ok())
        .or_else(|| {
            let managed = app_data_dir().join("bin").join(YT_DLP_BIN_NAME);
            atomic_write(&managed, &bytes).ok().map(|_| managed)
        });

    match target {
        Some(path) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
            }
            StreamResult::YtHelperInstalled(path)
        }
        None => {
            StreamResult::YtHelperFailed(format!("Не удалось сохранить {YT_DLP_BIN_NAME} на диск"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::ytm::model::{YtmItem, track};

    fn source(url: &str) -> ResolvedSource {
        let YtmItem::Track { item, .. } = track(
            "SampleID001",
            "Title".into(),
            "Artist".into(),
            None,
            None,
            None,
        ) else {
            unreachable!()
        };
        ResolvedSource {
            item,
            source: TrackSource::HttpVod {
                url: url.into(),
                ext: "webm".into(),
                headers: Vec::new(),
                cover_url: None,
            },
            duration_ms: None,
        }
    }

    #[test]
    fn cache_honors_signed_expiry_margin_and_default_ttl() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000);
        let mut cache = ResolvedCache::default();
        let signed = source("https://example.com/audio?expire=1300");
        cache.insert(&signed, now);
        assert!(
            cache
                .get(&signed.item.id, now + Duration::from_secs(239))
                .is_some()
        );
        assert!(
            cache
                .get(&signed.item.id, now + Duration::from_secs(240))
                .is_none()
        );
        let unsigned = source("https://example.com/audio");
        cache.insert(&unsigned, now);
        assert!(
            cache
                .get(
                    &unsigned.item.id,
                    now + DEFAULT_URL_TTL - Duration::from_secs(1)
                )
                .is_some()
        );
        assert!(
            cache
                .get(&unsigned.item.id, now + DEFAULT_URL_TTL)
                .is_none()
        );
    }

    #[test]
    fn force_refresh_bypasses_and_evicts_the_previous_resolution_even_on_failure() {
        let cache = Mutex::new(ResolvedCache::default());
        let first = source("https://example.com/first");
        let id = first.item.id.clone();
        resolve_cached(&cache, &id, false, || Ok(first.clone())).unwrap();
        let cached = resolve_cached(&cache, &id, false, || panic!("cache miss")).unwrap();
        assert!(
            matches!(cached.source, TrackSource::HttpVod { url, .. } if url.ends_with("/first"))
        );
        assert!(resolve_cached(&cache, &id, true, || Err("403/410 retry failed".into())).is_err());
        assert!(cache.lock().unwrap().get(&id, SystemTime::now()).is_none());
        resolve_cached(&cache, &id, false, || Ok(first)).unwrap();
        let fresh = resolve_cached(&cache, &id, true, || {
            Ok(source("https://example.com/fresh"))
        })
        .unwrap();
        assert!(
            matches!(fresh.source, TrackSource::HttpVod { url, .. } if url.ends_with("/fresh"))
        );
        let cached = resolve_cached(&cache, &id, false, || panic!("cache miss")).unwrap();
        assert!(
            matches!(cached.source, TrackSource::HttpVod { url, .. } if url.ends_with("/fresh"))
        );
    }

    #[test]
    #[ignore]
    fn live_ytm_smoke() {
        use crate::core::audio::decode::{DecodeStep, TrackDecoder};
        use crate::core::stream::http_source::RangeMediaSource;
        use crate::core::types::Playable;
        use crate::core::ytm::innertube::{MusicApi, agent, player_agent};
        use crate::core::ytm::model::BrowseTarget;
        use std::io::Read;
        use std::sync::atomic::AtomicBool;
        use std::time::Instant;

        let catalog = agent();
        let cancel = AtomicBool::new(false);
        let api = MusicApi::new(&catalog, None, &cancel);
        for trial in 1..=5 {
            let page = api
                .page(&BrowseTarget::Home, None)
                .unwrap_or_else(|e| panic!("Home trial {trial} failed: {e:?}"));
            assert!(
                !page.shelves.is_empty(),
                "Home trial {trial} returned empty shelves"
            );
            println!(
                "Home trial {trial}/5: OK ({} shelves)",
                page.shelves.len()
            );
        }

        let p_agent = player_agent();
        for (idx, video_id) in ["dQw4w9WgXcQ", "1trIirX1T7o"].into_iter().enumerate() {
            let YtmItem::Track { item, .. } = track(
                video_id,
                format!("YouTube · {video_id}"),
                "YouTube Music".into(),
                None,
                None,
                None,
            ) else {
                unreachable!()
            };
            let t0 = Instant::now();
            let (resolved, cacheable) =
                yt_resolve_with_policy(&p_agent, &item, false, &Session::Guest, None)
                    .unwrap_or_else(|e| panic!("yt_resolve_with_policy({video_id}) failed: {e}"));
            let elapsed_ms = t0.elapsed().as_millis();
            let TrackSource::HttpVod {
                url, ext, headers, ..
            } = resolved.source
            else {
                panic!("expected HttpVod source");
            };
            let ua = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
                .map(|(_, v)| v.as_str())
                .unwrap_or("");
            assert!(
                ua.contains("youtubeproducer") || ua.contains("Safari"),
                "expected pure-Rust InnerTube UA for {video_id}, got: {ua}"
            );
            println!(
                "yt_resolve[{video_id}]: OK in {elapsed_ms}ms (cacheable={cacheable}, ext={ext}, title={})",
                resolved.item.title
            );

            if idx == 0 {
                let mut src = RangeMediaSource::open_streaming(url.clone(), headers.clone())
                    .expect("RangeMediaSource::open_streaming failed");
                let mut buf = vec![0u8; 256 * 1024];
                let mut total = 0usize;
                while total < 1024 * 1024 {
                    let n = src.read(&mut buf).expect("RangeMediaSource::read failed");
                    assert!(n > 0, "unexpected EOF at {total} bytes");
                    total += n;
                }
                println!("RangeMediaSource::open_streaming: OK (read {total} bytes)");
            }

            let playable = Playable {
                track_id: (idx as u64) + 1,
                source: TrackSource::HttpVod {
                    url,
                    ext,
                    headers,
                    cover_url: resolved.item.thumbnail.clone(),
                },
                title: resolved.item.title,
                artist: resolved.item.artist,
                duration_ms: resolved.duration_ms,
            };
            let mut decoder =
                TrackDecoder::open(&playable, 48_000, 2, None).expect("TrackDecoder::open failed");
            let mut blocks = 0usize;
            while blocks < 4 {
                match decoder.next_block(1) {
                    DecodeStep::Block(_) => blocks += 1,
                    DecodeStep::Eof => panic!("unexpected EOF after {blocks} PCM blocks"),
                    DecodeStep::Error(e) => panic!("decode error on {video_id}: {e}"),
                }
            }
            println!("TrackDecoder[{video_id}]: OK (decoded {blocks} PCM blocks)");
        }
    }
}
