use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::Duration;
use symphonia::core::io::MediaSource;

const PAGE_SIZE: usize = 64 * 1024;
const MAX_CACHED_PAGES: usize = 384;
const MAX_PREWARMED: usize = 12;
const RETRY_DELAYS_MS: [u64; 4] = [30, 200, 500, 1000];
pub const EXPIRED_URL: &str = "Срок действия ссылки на аудио истёк";

static PREWARMED_FIRST_PAGE: LazyLock<Mutex<VecDeque<(String, u64, Vec<u8>)>>> =
    LazyLock::new(|| Mutex::new(VecDeque::new()));

pub fn clear_prewarm_cache() {
    if let Ok(mut guard) = PREWARMED_FIRST_PAGE.lock() {
        guard.clear();
    }
}

fn take_prewarmed_page(url: &str) -> Option<(u64, Vec<u8>)> {
    let guard = PREWARMED_FIRST_PAGE.lock().ok()?;
    guard
        .iter()
        .find(|(cached_url, _, _)| cached_url == url)
        .map(|(_, total, data)| (*total, data.clone()))
}

fn store_prewarmed_page(url: String, total: u64, data: Vec<u8>) {
    let Ok(mut guard) = PREWARMED_FIRST_PAGE.lock() else {
        return;
    };
    guard.retain(|(cached_url, _, _)| cached_url != &url);
    if guard.len() >= MAX_PREWARMED {
        guard.pop_front();
    }
    guard.push_back((url, total, data));
}

pub fn prewarm_url(url: &str, headers: &[(String, String)]) {
    if url.starts_with("cache://") || take_prewarmed_page(url).is_some() {
        return;
    }
    let agent = http_agent();
    let end = PAGE_SIZE as u64 - 1;
    let max_attempts = RETRY_DELAYS_MS.len() + 1;
    for attempt in 0..max_attempts {
        let res = (|| -> io::Result<(u64, Vec<u8>)> {
            let mut response = send_range_request(&agent, url, headers, 0, end, attempt > 0)?;
            read_range(&mut response, 0, end, None)
        })();
        match res {
            Ok((total, data)) => {
                store_prewarmed_page(url.to_owned(), total, data);
                return;
            }
            Err(err) if is_retryable_io(&err) && attempt + 1 < max_attempts => {
                thread::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt]));
            }
            Err(_) => return,
        }
    }
}

fn http_agent() -> ureq::Agent {
    crate::core::ytm::innertube::build_agent(
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(8)))
            .timeout_recv_response(Some(Duration::from_secs(12)))
            .timeout_recv_body(Some(Duration::from_secs(20)))
            .build(),
    )
}

fn send_range_request(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(String, String)],
    start: u64,
    end: u64,
    force_close: bool,
) -> io::Result<ureq::http::Response<ureq::Body>> {
    let mut req = agent
        .get(url)
        .header("Accept-Encoding", "identity")
        .header("Range", &format!("bytes={start}-{end}"));
    if force_close {
        req = req.header("Connection", "close");
    }
    for (key, value) in headers {
        if !key.eq_ignore_ascii_case("accept-encoding") && !key.eq_ignore_ascii_case("range") {
            req = req.header(key.as_str(), value.as_str());
        }
    }
    req.call().map_err(|error| match error {
        ureq::Error::StatusCode(403 | 410) => {
            io::Error::new(io::ErrorKind::PermissionDenied, EXPIRED_URL)
        }
        ureq::Error::StatusCode(code) if code != 429 && (400..=499).contains(&code) => {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Ошибка HTTP-потока: {code}"),
            )
        }
        _ => io::Error::other(format!("Ошибка HTTP-потока: {error}")),
    })
}

fn fetch_range_page(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(String, String)],
    index: u64,
    total_len: u64,
    stop: Option<&AtomicBool>,
) -> io::Result<Vec<u8>> {
    let start = index * PAGE_SIZE as u64;
    let end = start.saturating_add(PAGE_SIZE as u64 - 1);
    let clamped_end = end.min(total_len.saturating_sub(1));
    let max_attempts = RETRY_DELAYS_MS.len() + 1;
    let mut last_err = None;
    for attempt in 0..max_attempts {
        if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Отменено"));
        }
        let res = (|| -> io::Result<Vec<u8>> {
            let mut response = send_range_request(agent, url, headers, start, clamped_end, attempt > 0)?;
            let (_, data) = read_range(&mut response, start, end, Some(total_len))?;
            Ok(data)
        })();
        match res {
            Ok(data) => return Ok(data),
            Err(err) if is_retryable_io(&err) && attempt + 1 < max_attempts => {
                last_err = Some(err);
                thread::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt]));
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap())
}

fn is_retryable_io(err: &io::Error) -> bool {
    !matches!(
        err.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput
    )
}

struct Readahead {
    req_tx: crossbeam_channel::Sender<u64>,
    res_rx: crossbeam_channel::Receiver<(u64, Option<Vec<u8>>)>,
    inflight: HashSet<u64>,
    stop: Arc<AtomicBool>,
}

impl Readahead {
    fn spawn(url: String, headers: Vec<(String, String)>, total_len: u64) -> Self {
        let (req_tx, req_rx) = crossbeam_channel::bounded::<u64>(16);
        let (res_tx, res_rx) = crossbeam_channel::bounded::<(u64, Option<Vec<u8>>)>(16);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let _ = thread::Builder::new()
            .name("http-readahead".into())
            .spawn(move || {
                let agent = http_agent();
                while let Ok(page_idx) = req_rx.recv() {
                    if worker_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let data = fetch_range_page(
                        &agent,
                        &url,
                        &headers,
                        page_idx,
                        total_len,
                        Some(worker_stop.as_ref()),
                    )
                    .ok();
                    if worker_stop.load(Ordering::Acquire) {
                        break;
                    }
                    if res_tx.send((page_idx, data)).is_err() {
                        break;
                    }
                }
            });
        Self {
            req_tx,
            res_rx,
            inflight: HashSet::new(),
            stop,
        }
    }
}

pub struct RangeMediaSource {
    agent: ureq::Agent,
    url: String,
    headers: Vec<(String, String)>,
    total_len: Option<u64>,
    sequential: Option<Mutex<ureq::BodyReader<'static>>>,
    pos: u64,
    cache: HashMap<u64, Vec<u8>>,
    lru: VecDeque<u64>,
    readahead: Option<Readahead>,
    saved_to_disk: bool,
}

impl Drop for RangeMediaSource {
    fn drop(&mut self) {
        if let Some(ra) = &self.readahead {
            ra.stop.store(true, Ordering::Release);
        }
    }
}

impl RangeMediaSource {
    #[cfg(test)]
    pub fn open(url: String, headers: Vec<(String, String)>) -> io::Result<Self> {
        Self::open_inner(url, headers, false)
    }

    pub fn open_streaming(url: String, headers: Vec<(String, String)>) -> io::Result<Self> {
        Self::open_inner(url, headers, true)
    }

    fn open_inner(
        url: String,
        headers: Vec<(String, String)>,
        enable_readahead: bool,
    ) -> io::Result<Self> {
        let agent = http_agent();
        let mut source = Self {
            agent,
            url,
            headers,
            total_len: None,
            sequential: None,
            pos: 0,
            cache: HashMap::new(),
            lru: VecDeque::new(),
            readahead: None,
            saved_to_disk: false,
        };
        if let Some((total, data)) = take_prewarmed_page(&source.url) {
            source.total_len = Some(total);
            source.insert_page(0, data);
        } else {
            let end = PAGE_SIZE as u64 - 1;
            let max_attempts = RETRY_DELAYS_MS.len() + 1;
            let mut opened = false;
            for attempt in 0..max_attempts {
                let result = (|| -> io::Result<()> {
                    let mut response = source.request(0, end, attempt > 0)?;
                    if response.status().as_u16() == 200 {
                        source.total_len = response
                            .headers()
                            .get("content-length")
                            .and_then(|value| value.to_str().ok())
                            .and_then(|value| value.parse().ok());
                        source.sequential = Some(Mutex::new(response.into_body().into_reader()));
                    } else {
                        let (total, data) = read_range(&mut response, 0, end, None)?;
                        source.total_len = Some(total);
                        source.insert_page(0, data);
                    }
                    Ok(())
                })();
                match result {
                    Ok(()) => {
                        opened = true;
                        break;
                    }
                    Err(err) if is_retryable_io(&err) && attempt + 1 < max_attempts => {
                        thread::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt]));
                    }
                    Err(err) => return Err(err),
                }
            }
            if !opened {
                unreachable!();
            }
        }
        if enable_readahead
            && source.is_seekable()
            && let Some(total) = source.total_len
            && total > PAGE_SIZE as u64
        {
            source.readahead = Some(Readahead::spawn(
                source.url.clone(),
                source.headers.clone(),
                total,
            ));
            source.schedule_readahead(0);
        }
        Ok(source)
    }

    fn request(
        &self,
        start: u64,
        end: u64,
        force_close: bool,
    ) -> io::Result<ureq::http::Response<ureq::Body>> {
        send_range_request(
            &self.agent,
            &self.url,
            &self.headers,
            start,
            end,
            force_close,
        )
    }

    fn insert_page(&mut self, index: u64, data: Vec<u8>) {
        if self.cache.contains_key(&index) {
            if let Some(position) = self.lru.iter().position(|&page| page == index) {
                self.lru.remove(position);
            }
            self.lru.push_back(index);
            return;
        }
        if self.lru.len() == MAX_CACHED_PAGES
            && let Some(old) = self.lru.pop_front()
        {
            self.cache.remove(&old);
        }
        self.cache.insert(index, data);
        self.lru.push_back(index);
        self.maybe_persist_to_disk_cache();
    }

    fn maybe_persist_to_disk_cache(&mut self) {
        use crate::core::stream::audio_cache;
        if self.saved_to_disk || self.sequential.is_some() {
            return;
        }
        let Some(total) = self.total_len else {
            return;
        };
        if total == 0 || total > audio_cache::MAX_TRACK_BYTES {
            return;
        }
        let num_pages = total.div_ceil(PAGE_SIZE as u64);
        if self.cache.len() as u64 != num_pages {
            return;
        }
        self.saved_to_disk = true;
        let Some((video_id, ext)) = audio_cache::lookup_registered_url(&self.url) else {
            return;
        };
        let mut full = Vec::with_capacity(total as usize);
        for page_idx in 0..num_pages {
            let Some(chunk) = self.cache.get(&page_idx) else {
                return;
            };
            full.extend_from_slice(chunk);
        }
        full.truncate(total as usize);
        audio_cache::store_async(video_id, ext, full);
    }

    fn drain_readahead(&mut self) {
        let mut ready = Vec::new();
        if let Some(ra) = &mut self.readahead {
            while let Ok((pg, data)) = ra.res_rx.try_recv() {
                ra.inflight.remove(&pg);
                if let Some(bytes) = data {
                    ready.push((pg, bytes));
                }
            }
        }
        for (pg, bytes) in ready {
            self.insert_page(pg, bytes);
        }
    }

    fn schedule_readahead(&mut self, current_index: u64) {
        let Some(total_len) = self.total_len else {
            return;
        };
        let num_pages = total_len.div_ceil(PAGE_SIZE as u64);
        let Some(ra) = &mut self.readahead else {
            return;
        };
        for offset in 1..=2_u64 {
            let next_idx = current_index + offset;
            if next_idx >= num_pages
                || self.cache.contains_key(&next_idx)
                || ra.inflight.contains(&next_idx)
            {
                continue;
            }
            if ra.req_tx.try_send(next_idx).is_ok() {
                ra.inflight.insert(next_idx);
            }
        }
    }

    fn fetch_page(&mut self, index: u64) -> io::Result<&[u8]> {
        self.drain_readahead();
        if self.lru.back() == Some(&index) {
            self.schedule_readahead(index);
            return Ok(&self.cache[&index]);
        }
        if let Some(position) = self.lru.iter().position(|&page| page == index) {
            self.lru.remove(position);
            self.lru.push_back(index);
            self.schedule_readahead(index);
            return Ok(&self.cache[&index]);
        }
        if self
            .readahead
            .as_ref()
            .is_some_and(|ra| ra.inflight.contains(&index))
        {
            let mut waited_ready = Vec::new();
            let mut found = false;
            if let Some(ra) = &mut self.readahead {
                while ra.inflight.contains(&index) {
                    match ra.res_rx.recv_timeout(Duration::from_secs(10)) {
                        Ok((pg, data)) => {
                            ra.inflight.remove(&pg);
                            let is_target = pg == index;
                            if let Some(bytes) = data {
                                waited_ready.push((pg, bytes));
                                if is_target {
                                    found = true;
                                }
                            }
                            if is_target {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
            for (pg, bytes) in waited_ready {
                self.insert_page(pg, bytes);
            }
            if found && self.cache.contains_key(&index) {
                self.schedule_readahead(index);
                return Ok(&self.cache[&index]);
            }
        }
        let total_len = self.total_len.unwrap();
        let data = fetch_range_page(&self.agent, &self.url, &self.headers, index, total_len, None)?;
        self.insert_page(index, data);
        self.schedule_readahead(index);
        Ok(&self.cache[&index])
    }
}

fn read_range(
    response: &mut ureq::http::Response<ureq::Body>,
    start: u64,
    requested_end: u64,
    expected_total: Option<u64>,
) -> io::Result<(u64, Vec<u8>)> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Некорректный ответ HTTP Range (206 / Content-Range)",
        )
    };
    if response.status().as_u16() != 206 {
        return Err(invalid());
    }
    let value = response
        .headers()
        .get("content-range")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("bytes "))
        .ok_or_else(invalid)?;
    let (interval, total) = value.split_once('/').ok_or_else(invalid)?;
    let (from, to) = interval.split_once('-').ok_or_else(invalid)?;
    let total: u64 = total.parse().map_err(|_| invalid())?;
    let end = requested_end.min(total.saturating_sub(1));
    if total <= start
        || expected_total.is_some_and(|known| known != total)
        || from.parse() != Ok(start)
        || to.parse() != Ok(end)
    {
        return Err(invalid());
    }
    let length = end - start + 1;
    let mut bytes = Vec::with_capacity(length as usize);
    response
        .body_mut()
        .as_reader()
        .take(length + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 != length {
        return Err(invalid());
    }
    Ok((total, bytes))
}

impl Read for RangeMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(body) = &mut self.sequential {
            return body
                .get_mut()
                .map_err(|_| io::Error::other("HTTP-поток недоступен"))?
                .read(buf);
        }
        if buf.is_empty() || self.total_len.is_some_and(|len| self.pos >= len) {
            return Ok(0);
        }
        let offset = (self.pos % PAGE_SIZE as u64) as usize;
        let page = self.fetch_page(self.pos / PAGE_SIZE as u64)?;
        let count = (page.len() - offset).min(buf.len());
        buf[..count].copy_from_slice(&page[offset..offset + count]);
        self.pos += count as u64;
        Ok(count)
    }
}

impl Seek for RangeMediaSource {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        if !self.is_seekable() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "HTTP-поток без перемотки",
            ));
        }
        self.pos = match style {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
            SeekFrom::End(delta) => self.total_len.unwrap().checked_add_signed(delta),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Некорректная позиция"))?;
        Ok(self.pos)
    }
}

impl MediaSource for RangeMediaSource {
    fn is_seekable(&self) -> bool {
        self.sequential.is_none()
    }

    fn byte_len(&self) -> Option<u64> {
        self.total_len
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::{self, JoinHandle};

    pub struct Server {
        pub url: String,
        requests: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        worker: Option<JoinHandle<()>>,
    }

    impl Server {
        pub fn start(respond: impl Fn(&str) -> Vec<u8> + Send + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}/audio", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let (record, quit) = (requests.clone(), stop.clone());
            let worker = thread::spawn(move || {
                while !quit.load(Ordering::Acquire) {
                    let mut stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                            continue;
                        }
                        Err(error) => panic!("{error}"),
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut buffer = BufReader::new(&stream);
                    let mut request = String::new();
                    loop {
                        let mut line = String::new();
                        match buffer.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) if line == "\r\n" => break,
                            Ok(_) => request.push_str(&line),
                        }
                    }
                    if !request.is_empty() {
                        record.lock().unwrap().push(request.clone());
                        let _ = stream.write_all(&respond(&request));
                    }
                }
            });
            Self {
                url,
                requests,
                stop,
                worker: Some(worker),
            }
        }

        pub fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.worker.take().unwrap().join().unwrap();
        }
    }

    pub fn response(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
        let mut bytes = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n",
            body.len()
        )
        .into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }

    pub fn range(request: &str) -> (usize, usize) {
        let (start, end) = request
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("range: bytes=")
                    .and_then(|value| value.split_once('-'))
                    .map(|(start, end)| (start.parse().unwrap(), end.parse().unwrap()))
            })
            .expect("Range header");
        (start, end)
    }

    pub fn ranged_response(data: &[u8], request: &str) -> Vec<u8> {
        let (start, end) = range(request);
        let end = end.min(data.len() - 1);
        response(
            "206 Partial Content",
            &format!("Content-Range: bytes {start}-{end}/{}\r\n", data.len()),
            &data[start..=end],
        )
    }

    #[test]
    fn verifies_ranges_on_probe_and_every_fetch() {
        let data = [vec![11; PAGE_SIZE], vec![22; PAGE_SIZE], vec![33; 15]].concat();
        let server = Server::start(move |request| ranged_response(&data, request));
        let mut source = RangeMediaSource::open(server.url.clone(), Vec::new()).unwrap();
        source.seek(SeekFrom::Start(PAGE_SIZE as u64 - 2)).unwrap();
        let mut bytes = [0; 4];
        source.read_exact(&mut bytes).unwrap();
        assert_eq!(bytes, [11, 11, 22, 22]);
        assert_eq!(
            source.seek(SeekFrom::End(-2)).unwrap(),
            (PAGE_SIZE * 2 + 13) as u64
        );
        source.read_exact(&mut bytes[..2]).unwrap();
        assert_eq!(&bytes[..2], &[33, 33]);
        assert_eq!(source.read(&mut bytes).unwrap(), 0);
        let starts: Vec<_> = server
            .requests()
            .iter()
            .map(|request| range(request).0)
            .collect();
        assert_eq!(starts, [0, PAGE_SIZE, 2 * PAGE_SIZE]);

        for (start, end, len, status) in [
            (1, PAGE_SIZE - 1, PAGE_SIZE * 2, "206 Partial Content"),
            (0, PAGE_SIZE - 2, PAGE_SIZE * 2, "206 Partial Content"),
            (0, PAGE_SIZE - 1, PAGE_SIZE * 2, "201 Created"),
        ] {
            let invalid = Server::start(move |_| {
                response(
                    status,
                    &format!("Content-Range: bytes {start}-{end}/{len}\r\n"),
                    &vec![0; PAGE_SIZE],
                )
            });
            assert!(
                matches!(RangeMediaSource::open(invalid.url.clone(), vec![]), Err(error) if error.kind() == io::ErrorKind::InvalidData)
            );
        }

        let later = Server::start(move |request| {
            let (start, _) = range(request);
            let status = if start == 0 {
                "206 Partial Content"
            } else {
                "200 OK"
            };
            response(
                status,
                &format!(
                    "Content-Range: bytes 0-{}/{}\r\n",
                    PAGE_SIZE - 1,
                    2 * PAGE_SIZE
                ),
                &vec![0; PAGE_SIZE],
            )
        });
        let mut source = RangeMediaSource::open(later.url.clone(), vec![]).unwrap();
        source.seek(SeekFrom::Start(PAGE_SIZE as u64)).unwrap();
        assert_eq!(
            source.read(&mut bytes).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let bad_total = Server::start(move |request| {
            let (start, end) = range(request);
            let len = if start == 0 {
                2 * PAGE_SIZE
            } else {
                3 * PAGE_SIZE
            };
            response(
                "206 Partial Content",
                &format!("Content-Range: bytes {start}-{end}/{len}\r\n"),
                &vec![0; PAGE_SIZE],
            )
        });
        let mut source = RangeMediaSource::open(bad_total.url.clone(), vec![]).unwrap();
        source.seek(SeekFrom::Start(PAGE_SIZE as u64)).unwrap();
        assert_eq!(
            source.read(&mut bytes).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn ignored_range_streams_the_original_body_once() {
        let data = [vec![5; PAGE_SIZE], vec![6; PAGE_SIZE], vec![7; 21]].concat();
        let expected = data.clone();
        let server = Server::start(move |_| response("200 OK", "", &data));
        let mut source = RangeMediaSource::open(server.url.clone(), Vec::new()).unwrap();
        assert!(!source.is_seekable());
        assert_eq!(
            source.seek(SeekFrom::Start(0)).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        let mut received = Vec::new();
        source.read_to_end(&mut received).unwrap();
        assert_eq!(received, expected);
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn a_hit_promotes_the_page_before_lru_eviction() {
        let server = Server::start(move |request| {
            let (start, end) = range(request);
            let total = (MAX_CACHED_PAGES + 2) * PAGE_SIZE;
            response(
                "206 Partial Content",
                &format!("Content-Range: bytes {start}-{end}/{total}\r\n"),
                &vec![(start / PAGE_SIZE) as u8; PAGE_SIZE],
            )
        });
        let mut source = RangeMediaSource::open(server.url.clone(), vec![]).unwrap();
        fn read_page(source: &mut RangeMediaSource, page: usize) {
            source
                .seek(SeekFrom::Start((page * PAGE_SIZE) as u64))
                .unwrap();
            let mut byte = [0];
            source.read_exact(&mut byte).unwrap();
            assert_eq!(byte[0], page as u8);
        }
        for page in 1..MAX_CACHED_PAGES {
            read_page(&mut source, page);
        }
        read_page(&mut source, 0);
        read_page(&mut source, MAX_CACHED_PAGES);
        assert_eq!(source.cache.len(), MAX_CACHED_PAGES);
        read_page(&mut source, 0);
        read_page(&mut source, 1);
        let starts: Vec<_> = server
            .requests()
            .iter()
            .map(|request| range(request).0)
            .collect();
        assert_eq!(starts.iter().filter(|&&start| start == 0).count(), 1);
        assert_eq!(
            starts.iter().filter(|&&start| start == PAGE_SIZE).count(),
            2
        );
    }

    #[test]
    fn random_access_m4a_reports_missing_range() {
        use crate::core::audio::decode::TrackDecoder;
        use crate::core::types::{Playable, TrackSource};
        let mdat_before_moov = [
            b"\x00\x00\x00\x18ftypM4A \x00\x00\x00\x00isomM4A ".as_slice(),
            b"\x00\x00\x00\x08mdat",
        ]
        .concat();
        let server = Server::start(move |_| response("200 OK", "", &mdat_before_moov));
        let playable = Playable {
            track_id: 1,
            title: "Test".into(),
            artist: String::new(),
            duration_ms: None,
            source: TrackSource::HttpVod {
                url: server.url.clone(),
                ext: "m4a".into(),
                headers: Vec::new(),
                cover_url: None,
            },
        };
        let error = TrackDecoder::open(&playable, 48_000, 1, None)
            .err()
            .unwrap();
        assert!(
            error.contains("M4A") && error.contains("HTTP Range"),
            "{error}"
        );
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn retries_transient_tcp_drops_on_open_and_fetch_page() {
        use std::sync::atomic::AtomicUsize;

        let data = [vec![11; PAGE_SIZE], vec![22; PAGE_SIZE], vec![33; 15]].concat();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_ref = Arc::clone(&attempts);
        let server = Server::start(move |request| {
            let attempt = attempts_ref.fetch_add(1, Ordering::Relaxed);
            if attempt == 0 || attempt == 2 {
                // Drop connection immediately without HTTP response to simulate TCP RST / EOF.
                Vec::new()
            } else {
                ranged_response(&data, request)
            }
        });
        let mut source = RangeMediaSource::open(server.url.clone(), Vec::new()).unwrap();
        source.seek(SeekFrom::Start(PAGE_SIZE as u64)).unwrap();
        let mut bytes = [0; 4];
        source.read_exact(&mut bytes).unwrap();
        assert_eq!(bytes, [22, 22, 22, 22]);
        assert_eq!(attempts.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn prewarm_url_serves_open_without_extra_network_request() {
        let data = [vec![42; PAGE_SIZE], vec![99; 1024]].concat();
        let server = Server::start(move |request| ranged_response(&data, request));
        prewarm_url(&server.url, &[]);
        assert_eq!(server.requests().len(), 1);
        let mut source = RangeMediaSource::open(server.url.clone(), Vec::new()).unwrap();
        assert_eq!(server.requests().len(), 1);
        let mut head = [0u8; 4];
        source.read_exact(&mut head).unwrap();
        assert_eq!(head, [42, 42, 42, 42]);
        assert_eq!(server.requests().len(), 1);
        clear_prewarm_cache();
    }
}
