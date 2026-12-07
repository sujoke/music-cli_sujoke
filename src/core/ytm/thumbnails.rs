use crate::core::art::{AsciiFrame, square_half_blocks, thumbnail_raster};
use crossbeam_channel::{Sender, bounded};
use image::{ImageReader, RgbaImage};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Cursor, Read};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const SMALL_SIDE: u16 = 8;
pub const LARGE_SIDE: u16 = 16;
const CACHE_BUDGET: usize = 32 * 1024 * 1024;
const MAX_PENDING: usize = 64;
const WORKERS: usize = 2;
const MAX_BYTES: u64 = 2 * 1024 * 1024;
const RETRY_DELAY: Duration = Duration::from_secs(5);

pub struct Thumbnail {
    pub id: u64,
    pub half_blocks: AsciiFrame,
    pub rgba: Arc<RgbaImage>,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct ThumbnailKey {
    url: String,
    side: u16,
}

struct Cached {
    thumbnail: Option<Arc<Thumbnail>>,
    charge: usize,
    last_used: u64,
    retry_at: Instant,
}

#[derive(Default)]
struct State {
    cache: HashMap<ThumbnailKey, Cached>,
    pending: VecDeque<ThumbnailKey>,
    active: HashSet<ThumbnailKey>,
    bytes: usize,
    tick: u64,
    serial: u64,
}

impl State {
    fn schedule(&mut self, url: &str, side: u16, now: Instant) -> Option<Arc<Thumbnail>> {
        let key = ThumbnailKey {
            url: url.into(),
            side,
        };
        if let Some(entry) = self.cache.get_mut(&key)
            && (entry.thumbnail.is_some() || entry.retry_at > now)
        {
            self.tick += 1;
            entry.last_used = self.tick;
            return entry.thumbnail.clone();
        }
        if self.pending.len() < MAX_PENDING
            && !self.active.contains(&key)
            && !self.pending.contains(&key)
        {
            self.pending.push_back(key);
        }
        None
    }

    fn store(&mut self, key: ThumbnailKey, mut thumbnail: Option<Thumbnail>, budget: usize) {
        self.active.remove(&key);
        if let Some(previous) = self.cache.remove(&key) {
            self.bytes -= previous.charge;
        }
        let charge = key.url.capacity()
            + std::mem::size_of::<(ThumbnailKey, Cached)>()
            + thumbnail.as_ref().map_or(0, |art| {
                art.rgba.as_raw().capacity()
                    + art.half_blocks.cells.capacity()
                        * std::mem::size_of::<crate::core::art::AsciiCell>()
                    + std::mem::size_of::<Thumbnail>()
            });
        if charge > budget {
            return;
        }
        while self.bytes + charge > budget {
            let oldest = self
                .cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone())
                .expect("nonempty thumbnail cache");
            self.bytes -= self.cache.remove(&oldest).unwrap().charge;
        }
        self.tick += 1;
        self.serial += 1;
        if let Some(art) = &mut thumbnail {
            art.id = self.serial;
        }
        self.bytes += charge;
        self.cache.insert(
            key,
            Cached {
                thumbnail: thumbnail.map(Arc::new),
                charge,
                last_used: self.tick,
                retry_at: Instant::now() + RETRY_DELAY,
            },
        );
    }
}

#[derive(Default)]
pub struct ThumbnailLoader {
    worker: Option<(Sender<()>, Arc<Mutex<State>>)>,
}

impl ThumbnailLoader {
    pub fn visible(
        &mut self,
        urls: &[&str],
        nearby: &[&str],
        large: bool,
    ) -> Vec<Option<Arc<Thumbnail>>> {
        if urls.is_empty() && nearby.is_empty() && self.worker.is_none() {
            return Vec::new();
        }
        let (wake, shared) = self.worker.get_or_insert_with(|| {
            let agent = crate::core::ytm::innertube::build_agent(
                ureq::Agent::config_builder()
                    .timeout_connect(Some(Duration::from_secs(5)))
                    .timeout_global(Some(Duration::from_secs(8)))
                    .build(),
            );
            spawn(move |key| download(&agent, &key.url).and_then(|bytes| decode(&bytes, key.side)))
        });
        let mut state = shared.lock().unwrap();
        state.pending.clear();
        let now = Instant::now();
        let side = if large { LARGE_SIDE } else { SMALL_SIDE };
        let images = urls
            .iter()
            .map(|url| state.schedule(url, side, now))
            .collect();
        for url in nearby {
            state.schedule(url, side, now);
        }
        for _ in 0..state.pending.len().min(WORKERS) {
            let _ = wake.try_send(());
        }
        images
    }
}

fn spawn(
    fetch: impl Fn(&ThumbnailKey) -> Option<Thumbnail> + Sync + Send + 'static,
) -> (Sender<()>, Arc<Mutex<State>>) {
    let (wake, requests) = bounded(WORKERS);
    let state = Arc::new(Mutex::new(State::default()));
    let fetch = Arc::new(fetch);
    for index in 0..WORKERS {
        let shared = Arc::clone(&state);
        let requests = requests.clone();
        let fetch = Arc::clone(&fetch);
        std::thread::Builder::new()
            .name(format!("ytm-thumbnail-{index}"))
            .spawn(move || {
                while requests.recv().is_ok() {
                    loop {
                        let key = {
                            let mut state = shared.lock().unwrap();
                            let Some(key) = state.pending.pop_front() else {
                                break;
                            };
                            state.active.insert(key.clone());
                            key
                        };
                        let thumbnail = fetch(&key);
                        shared.lock().unwrap().store(key, thumbnail, CACHE_BUDGET);
                    }
                }
            })
            .expect("YouTube Music thumbnail worker");
    }
    (wake, state)
}

fn download(agent: &ureq::Agent, url: &str) -> Option<Vec<u8>> {
    if url.len() > 8192 || url::Url::parse(url).ok()?.scheme() != "https" {
        return None;
    }
    for attempt in 0..2 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
        let mut req = agent.get(url);
        if attempt > 0 {
            req = req.header("Connection", "close");
        }
        let mut response = match req.call() {
            Ok(resp) => resp,
            Err(err) if crate::core::ytm::innertube::is_retryable_error(&err) && attempt == 0 => {
                continue;
            }
            Err(_) => return None,
        };
        let mut bytes = Vec::new();
        if response
            .body_mut()
            .as_reader()
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .is_ok()
        {
            return (bytes.len() as u64 <= MAX_BYTES).then_some(bytes);
        }
    }
    None
}

fn decode(bytes: &[u8], side: u16) -> Option<Thumbnail> {
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2_048);
    limits.max_image_height = Some(2_048);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    let rgba = thumbnail_raster(&image, u32::from(side) * 12);
    let symbols = thumbnail_raster(&image, side.into());
    Some(Thumbnail {
        id: 0,
        half_blocks: square_half_blocks(&symbols),
        rgba: Arc::new(rgba),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, ImageFormat, Rgb, RgbImage};

    fn sample() -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        let image = RgbImage::from_fn(8, 8, |_, y| {
            if y % 2 == 0 {
                Rgb([255, 0, 0])
            } else {
                Rgb([0, 0, 255])
            }
        });
        DynamicImage::ImageRgb8(image)
            .write_to(&mut bytes, ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    fn two_workers_prioritize_visible_requests_and_dedupe_url_and_size() {
        let bytes = sample();
        let (started, calls) = bounded(8);
        let (release, proceed) = bounded(8);
        let mut loader = ThumbnailLoader {
            worker: Some(spawn(move |key| {
                started.send(key.clone()).ok()?;
                proceed.recv_timeout(Duration::from_secs(2)).ok()?;
                decode(&bytes, key.side)
            })),
        };
        let visible = ["https://example.com/a", "https://example.com/b"];
        let nearby = ["https://example.com/c"];
        assert!(
            loader
                .visible(&[visible[0], visible[0], visible[1]], &nearby, false)
                .iter()
                .all(Option::is_none)
        );
        let next = || calls.recv_timeout(Duration::from_secs(2)).unwrap();
        let first = next();
        let second = next();
        assert_ne!(first, second);
        for key in [first, second] {
            assert!(visible.contains(&key.url.as_str()));
            assert_eq!(key.side, SMALL_SIDE);
        }
        loader.visible(&visible, &nearby, false);
        assert!(calls.try_recv().is_err());
        release.send(()).unwrap();
        assert_eq!(next().url, nearby[0]);
        release.send(()).unwrap();
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let frame = loop {
            if let Some(frame) = loader.visible(&visible[..1], &[], false)[0].clone() {
                break frame;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!((frame.half_blocks.width, frame.half_blocks.height), (8, 4));
        assert_eq!(frame.half_blocks.cells[0].fg.r, 255);
        assert_eq!(frame.half_blocks.cells[0].bg.unwrap().b, 255);
        assert_eq!(frame.rgba.dimensions(), (96, 96));
        assert!(Arc::ptr_eq(
            &frame,
            loader.visible(&visible[..1], &[], false)[0]
                .as_ref()
                .unwrap()
        ));
        assert!(loader.visible(&visible[..1], &[], true)[0].is_none());
        assert_eq!(next().side, LARGE_SIDE);
        release.send(()).unwrap();
    }

    #[test]
    fn shared_lru_evicts_the_oldest_entries_before_crossing_32_mib() {
        let mut state = State::default();
        let art = Arc::new(RgbaImage::new(192, 192));
        let key = |number| ThumbnailKey {
            url: format!("https://example.com/{number}"),
            side: LARGE_SIDE,
        };
        for number in 0..230 {
            if number > 0 {
                state
                    .schedule(&key(0).url, LARGE_SIDE, Instant::now())
                    .unwrap();
            }
            state.store(
                key(number),
                Some(Thumbnail {
                    id: 0,
                    half_blocks: AsciiFrame::default(),
                    rgba: art.clone(),
                }),
                CACHE_BUDGET,
            );
            assert!(state.bytes <= CACHE_BUDGET);
        }
        assert!(state.cache.contains_key(&key(0)));
        assert!(!state.cache.contains_key(&key(1)));
        assert!(state.cache.contains_key(&key(229)));
        assert_eq!(
            state.bytes,
            state
                .cache
                .values()
                .map(|entry| entry.charge)
                .sum::<usize>()
        );
    }
}
