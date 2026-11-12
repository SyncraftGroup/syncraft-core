use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::stream::{FuturesUnordered, StreamExt};
use reqwest::StatusCode;
use reqwest::header::{RANGE, RETRY_AFTER};
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::{Error, download::ResolvedFile, progress::Progress};

const USER_AGENT: &str = "syncraft-core/0.1";

/// Tuning knobs for the multi-source downloader.
#[derive(Debug, Clone)]
pub struct DownloaderConfig {
    /// Number of files downloaded at the same time.
    pub max_files: usize,
    /// Number of chunks of one file downloaded at the same time.
    pub threads_per_file: usize,
    /// Files below this size use a single stream.
    pub min_split_size: u64,
    /// Preferred chunk size for split downloads.
    pub chunk_size: u64,
    /// Time allowed for the TCP/TLS connection (and proxy handshake).
    pub connect_timeout: Duration,
    /// A source that sends no bytes for this long is abandoned.
    pub idle_timeout: Duration,
    /// Hard limit for one chunk request, in addition to the idle watchdog.
    pub request_timeout: Duration,
    /// Warm-up period before the minimum-speed watchdog may abort a stream.
    pub speed_grace: Duration,
    /// Minimum sustained bytes/second. Sources that trickle below this are
    /// abandoned so they cannot pin a worker at (almost) zero speed.
    pub min_speed: u64,
    /// Retries per chunk / per single-stream source.
    pub retry: usize,
    /// Consecutive failures after which a source is dropped for this file.
    pub source_failure_threshold: u32,
    /// Optional proxy URL (`http://`, `https://`, `socks5://`, `socks5h://`).
    /// `None` respects the system/environment proxy settings.
    pub proxy: Option<String>,
}

impl Default for DownloaderConfig {
    fn default() -> Self {
        Self {
            max_files: 8,
            threads_per_file: 4,
            min_split_size: 1024 * 1024,
            chunk_size: 1024 * 1024,
            connect_timeout: Duration::from_secs(8),
            idle_timeout: Duration::from_secs(12),
            request_timeout: Duration::from_secs(600),
            speed_grace: Duration::from_secs(6),
            // A low floor: enough to reject a connection that only trickles,
            // while still allowing genuinely slow links to finish.
            min_speed: 1024,
            retry: 3,
            source_failure_threshold: 2,
            proxy: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Chunk {
    index: usize,
    start: u64,
    end: u64,
}

const HEALTH_TTL: Duration = Duration::from_secs(300);
/// Unknown sources are assumed to be at least this fast when ordering. A
/// measured source below this value is tried after the unknown ones.
const NEUTRAL_SPEED: f64 = 256.0 * 1024.0;
/// Backoff used when a mirror answers 429/503 without `Retry-After`.
const DEFAULT_RATE_LIMIT_WAIT: Duration = Duration::from_secs(2);
/// Upper bound for a single rate-limit sleep.
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(16);

fn rate_limit_wait(wait: Option<Duration>, attempt: usize) -> Duration {
    wait.unwrap_or_else(|| {
        let factor = 1u32 << attempt.min(3);
        DEFAULT_RATE_LIMIT_WAIT
            .saturating_mul(factor)
            .min(MAX_RATE_LIMIT_WAIT)
    })
}

/// A measured download source. Speeds are shared between files so later files
/// already know which mirror is worth trying first.
#[derive(Default)]
struct SourceHealth {
    entries: HashMap<String, HealthEntry>,
    /// Sources that answered 429/503 are skipped until this instant.
    cooldowns: HashMap<String, Instant>,
}

struct HealthEntry {
    speed: f64,
    updated: Instant,
}

impl SourceHealth {
    fn key(url: &str) -> String {
        let Some((_, rest)) = url.split_once("://") else {
            return url.to_string();
        };
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        let class = if path.starts_with("maven/")
            || path.starts_with("repository/")
            || path.contains("/repository/")
        {
            "maven"
        } else if path.starts_with("assets") {
            "assets"
        } else if path.contains("objects") {
            "objects"
        } else {
            "misc"
        };
        format!("{host}/{class}")
    }

    fn score(&self, url: &str) -> Option<f64> {
        let entry = self.entries.get(&Self::key(url))?;
        (entry.updated.elapsed() <= HEALTH_TTL).then_some(entry.speed)
    }

    fn record_success(&mut self, url: &str, speed: f64) {
        if !speed.is_finite() || speed <= 0.0 {
            return;
        }
        let now = Instant::now();
        let entry = self.entries.entry(Self::key(url)).or_insert(HealthEntry {
            speed,
            updated: now,
        });
        entry.speed = entry.speed * 0.4 + speed * 0.6;
        entry.updated = now;
    }

    fn record_failure(&mut self, url: &str) {
        // Drop the source below every unknown one immediately. It becomes
        // eligible again as "unknown" after HEALTH_TTL.
        self.entries.insert(
            Self::key(url),
            HealthEntry {
                speed: 1.0,
                updated: Instant::now(),
            },
        );
    }

    /// A source that failed recently. Such a source is skipped while a healthy
    /// alternative exists, so a dead mirror is not retried by every file.
    fn is_failed(&self, url: &str) -> bool {
        self.score(url).is_some_and(|speed| speed <= 1.0)
    }

    fn record_rate_limited(&mut self, url: &str, wait: Duration) {
        self.cooldowns.insert(
            Self::key(url),
            Instant::now() + wait.min(MAX_RATE_LIMIT_WAIT),
        );
    }

    fn cooling(&self, url: &str) -> bool {
        self.cooldown_remaining(url).is_some()
    }

    fn cooldown_remaining(&self, url: &str) -> Option<Duration> {
        let until = self.cooldowns.get(&Self::key(url))?;
        let now = Instant::now();
        (*until > now).then(|| *until - now)
    }
}

/// Per-file source set. A source is disabled for the rest of the file after
/// `failure_threshold` consecutive failures, so a dead mirror is not retried by
/// every chunk.
struct SourcePool {
    slots: Vec<SourceSlot>,
    failure_threshold: u32,
}

struct SourceSlot {
    url: String,
    active: usize,
    failures: u32,
    disabled: bool,
    /// Set when the source answers 429/503; it is skipped until this instant.
    cooldown_until: Option<Instant>,
}

impl SourcePool {
    fn new(urls: Vec<String>, failure_threshold: u32) -> Self {
        Self {
            slots: urls
                .into_iter()
                .map(|url| SourceSlot {
                    url,
                    active: 0,
                    failures: 0,
                    disabled: false,
                    cooldown_until: None,
                })
                .collect(),
            failure_threshold: failure_threshold.max(1),
        }
    }

    /// Picks the healthy source with the fewest in-flight chunks.
    fn pick(&mut self) -> Option<(usize, String)> {
        let now = Instant::now();
        for slot in &mut self.slots {
            if slot.cooldown_until.is_some_and(|until| until <= now) {
                slot.cooldown_until = None;
            }
        }

        let mut best: Option<usize> = None;
        for (index, slot) in self.slots.iter().enumerate() {
            if slot.disabled
                || slot.failures >= self.failure_threshold
                || slot.cooldown_until.is_some()
            {
                continue;
            }
            best = match best {
                None => Some(index),
                Some(current) => {
                    let candidate = (slot.failures, slot.active);
                    let chosen = (self.slots[current].failures, self.slots[current].active);
                    if candidate < chosen {
                        Some(index)
                    } else {
                        Some(current)
                    }
                }
            };
        }
        let index = best?;
        self.slots[index].active += 1;
        Some((index, self.slots[index].url.clone()))
    }

    fn release_success(&mut self, index: usize) {
        if let Some(slot) = self.slots.get_mut(index) {
            slot.active = slot.active.saturating_sub(1);
            slot.failures = 0;
        }
    }

    fn release_failure(&mut self, index: usize) {
        if let Some(slot) = self.slots.get_mut(index) {
            slot.active = slot.active.saturating_sub(1);
            slot.failures += 1;
            if slot.failures >= self.failure_threshold {
                slot.disabled = true;
            }
        }
    }

    /// Releases a slot that answered 429/503 and puts it in a short cooldown.
    fn release_rate_limited(&mut self, index: usize, wait: Duration) {
        if let Some(slot) = self.slots.get_mut(index) {
            slot.active = slot.active.saturating_sub(1);
            slot.cooldown_until = Some(Instant::now() + wait.min(MAX_RATE_LIMIT_WAIT));
        }
    }

    /// Shortest remaining cooldown, used when every source is cooling down.
    fn soonest_cooldown(&self) -> Option<Duration> {
        let now = Instant::now();
        self.slots
            .iter()
            .filter_map(|slot| slot.cooldown_until)
            .filter(|until| *until > now)
            .map(|until| until - now)
            .min()
    }
}

struct ProgressTracker<'a> {
    name: &'a str,
    progress: Option<&'a dyn Progress>,
    total: AtomicU64,
}

impl<'a> ProgressTracker<'a> {
    fn new(name: &'a str, progress: Option<&'a dyn Progress>, size: Option<u64>) -> Self {
        let tracker = Self {
            name,
            progress,
            total: AtomicU64::new(size.unwrap_or(0)),
        };
        if let (Some(progress), Some(size)) = (progress, size) {
            progress.file_total(name, size);
        }
        tracker
    }

    fn set_total(&self, size: u64) {
        if size == 0 || size == self.total.load(Ordering::Relaxed) {
            return;
        }
        self.total.store(size, Ordering::Relaxed);
        if let Some(progress) = self.progress {
            progress.file_total(self.name, size);
        }
    }

    fn add(&self, bytes: u64) {
        if let Some(progress) = self.progress {
            progress.file_inc(self.name, bytes);
        }
    }
}

/// Multi-source, multi-chunk downloader.
///
/// * Splits large files into chunks and distributes them across mirror URLs.
/// * Never waits forever on a dead source: connection, idle and minimum-speed
///   watchdogs abandon it and the chunk is reassigned.
/// * Falls back to a single raced stream for small files or servers that do not
///   support `Range`.
/// * Supports an explicit HTTP/HTTPS/SOCKS5 proxy.
pub struct Downloader {
    client: reqwest::Client,
    config: DownloaderConfig,
    files: Semaphore,
    health: Arc<Mutex<SourceHealth>>,
}

impl Downloader {
    pub fn new(config: DownloaderConfig) -> Result<Self, Error> {
        let mut builder = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::limited(10))
            // Many parallel range requests behave better on separate HTTP/1.1
            // connections; HTTP/2 flow control throttles them.
            .http1_only()
            .connect_timeout(config.connect_timeout)
            // Socket-level idle guard, in addition to the per-read timeout used
            // while streaming (which lets us reassign the chunk immediately).
            .read_timeout(config.idle_timeout)
            .timeout(config.request_timeout)
            .pool_max_idle_per_host(config.threads_per_file.max(1));

        if let Some(proxy) = config
            .proxy
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            let proxy = reqwest::Proxy::all(proxy)
                .map_err(|error| Error::Other(format!("invalid proxy `{proxy}`: {error}")))?;
            builder = builder.proxy(proxy);
        }

        let client = builder.build()?;
        let max_files = config.max_files.max(1);
        Ok(Self {
            client,
            config,
            files: Semaphore::new(max_files),
            health: Arc::new(Mutex::new(SourceHealth::default())),
        })
    }

    pub async fn ensure_all<'a, I>(
        &self,
        files: I,
        progress: Option<&dyn Progress>,
    ) -> Result<(), Error>
    where
        I: IntoIterator<Item = &'a ResolvedFile>,
    {
        let files: Vec<_> = files.into_iter().collect();

        if let Some(progress) = progress {
            progress.add_total(files.len() as u64);
        }

        let mut futures = FuturesUnordered::new();
        for file in files {
            let name = file
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("unknown");
            // `file_start` is emitted by `ensure_file` once a worker actually
            // picks the file up. Emitting it here would create one UI row (or
            // terminal bar) for every file in the batch, including thousands
            // of queued assets.
            futures.push(async move { self.ensure(file, name, progress).await });
        }

        while let Some(result) = futures.next().await {
            result?;
            if let Some(progress) = progress {
                progress.overall_inc();
            }
        }
        Ok(())
    }

    /// Downloads one file (respecting `max_files`).
    pub async fn ensure_one(
        &self,
        file: &ResolvedFile,
        progress: Option<&dyn Progress>,
        name: &str,
    ) -> Result<(), Error> {
        let _permit = self
            .files
            .acquire()
            .await
            .map_err(|_| Error::Other("download semaphore closed".into()))?;
        self.ensure_file(file, progress, name).await
    }

    async fn ensure(
        &self,
        file: &ResolvedFile,
        name: &str,
        progress: Option<&dyn Progress>,
    ) -> Result<(), Error> {
        let _permit = self
            .files
            .acquire()
            .await
            .map_err(|_| Error::Other("download semaphore closed".into()))?;
        self.ensure_file(file, progress, name).await
    }

    async fn ensure_file(
        &self,
        file: &ResolvedFile,
        progress: Option<&dyn Progress>,
        name: &str,
    ) -> Result<(), Error> {
        if file.verified().await? {
            if let Some(progress) = progress {
                progress.file_done(name);
            }
            return Ok(());
        }
        if let Some(parent) = file.path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        if let Some(progress) = progress {
            progress.file_start(name, file.size.unwrap_or(0) as u64);
        }

        let mut last_error = None;
        let mut attempt = 0usize;
        let mut rate_limit_retries = 0usize;
        while attempt <= self.config.retry {
            match self.download(file, name, progress).await {
                Ok(()) => {
                    if file.verified().await? {
                        if let Some(progress) = progress {
                            progress.file_done(name);
                        }
                        return Ok(());
                    }
                    last_error = Some(Error::Other(format!(
                        "downloaded file failed verification: {}",
                        file.path.display()
                    )));
                    attempt += 1;
                }
                Err(Error::RateLimited(wait)) => {
                    // Rate limiting is expected on BMCLAPI and should not burn
                    // the normal retry budget. Back off and try again.
                    if rate_limit_retries < 8 {
                        rate_limit_retries += 1;
                        tokio::time::sleep(rate_limit_wait(wait, rate_limit_retries)).await;
                        continue;
                    }
                    last_error = Some(Error::RateLimited(wait));
                    attempt += 1;
                }
                Err(error) => {
                    last_error = Some(error);
                    attempt += 1;
                }
            }
            if attempt <= self.config.retry {
                tokio::time::sleep(Duration::from_millis(400 * attempt as u64)).await;
            }
        }
        let error = last_error.unwrap_or_else(|| Error::Other("download failed".into()));
        if let Some(progress) = progress {
            progress.file_failed(name, &error.to_string());
        }
        Err(error)
    }

    async fn download(
        &self,
        file: &ResolvedFile,
        name: &str,
        progress: Option<&dyn Progress>,
    ) -> Result<(), Error> {
        let mut urls = file.url.clone().unwrap_or_default();
        let mut seen = HashSet::new();
        urls.retain(|url| !url.trim().is_empty() && seen.insert(url.clone()));
        if urls.is_empty() {
            return Err(Error::Other(format!(
                "no download URL for {}",
                file.path.display()
            )));
        }
        let ordered = self.ordered_sources(&urls);
        // Skip sources that failed or are cooling down from a 429, as long as a
        // healthy alternative remains.
        let (urls, cooldown) = {
            let health = self.health.lock().unwrap();
            let filtered: Vec<String> = ordered
                .iter()
                .filter(|url| !health.is_failed(url) && !health.cooling(url))
                .cloned()
                .collect();
            if filtered.is_empty() {
                let wait = ordered
                    .iter()
                    .filter_map(|url| health.cooldown_remaining(url))
                    .min();
                (ordered, wait)
            } else {
                (filtered, None)
            }
        };
        if let Some(wait) = cooldown {
            tokio::time::sleep(wait.min(Duration::from_secs(10))).await;
        }

        let size = file.size.map(|size| size as u64);
        let tracker = ProgressTracker::new(name, progress, size);

        if let Some(size) = size
            && size >= self.config.min_split_size
            && self.config.threads_per_file > 1
            && plan_chunks(size, self.config.chunk_size).len() > 1
        {
            match self.download_split(&urls, file, size, &tracker).await {
                Ok(()) => return Ok(()),
                // The server ignored `Range`; retrying as a single stream is
                // cheaper than failing.
                Err(Error::RangeUnsupported) => {}
                Err(error) => return Err(error),
            }
        }

        self.download_single(&urls, file, &tracker).await
    }

    fn ordered_sources(&self, urls: &[String]) -> Vec<String> {
        let health = self.health.lock().unwrap();
        let mut scored: Vec<(usize, String, f64, bool)> = urls
            .iter()
            .enumerate()
            .map(|(index, url)| {
                (
                    index,
                    url.clone(),
                    health.score(url).unwrap_or(NEUTRAL_SPEED),
                    health.cooling(url),
                )
            })
            .collect();
        scored.sort_by(|a, b| {
            // `false` (not cooling) sorts before `true`.
            a.3.cmp(&b.3)
                .then_with(|| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal))
                .then_with(|| a.0.cmp(&b.0))
        });
        scored.into_iter().map(|(_, url, _, _)| url).collect()
    }

    async fn download_split(
        &self,
        urls: &[String],
        file: &ResolvedFile,
        size: u64,
        tracker: &ProgressTracker<'_>,
    ) -> Result<(), Error> {
        let chunks = plan_chunks(size, self.config.chunk_size);
        let parts = parts_dir(&file.path);
        tokio::fs::create_dir_all(&parts).await?;

        let pool = Arc::new(Mutex::new(SourcePool::new(
            urls.to_vec(),
            self.config.source_failure_threshold,
        )));

        let mut stream = futures::stream::iter(chunks.iter().copied().map(|chunk| {
            let pool = Arc::clone(&pool);
            let parts = parts.clone();
            async move { self.download_chunk(chunk, &pool, &parts, tracker).await }
        }))
        .buffer_unordered(self.config.threads_per_file.max(1));

        while let Some(result) = stream.next().await {
            if let Err(error) = result {
                // Dropping the stream cancels the sibling chunks.
                drop(stream);
                let _ = tokio::fs::remove_dir_all(&parts).await;
                return Err(error);
            }
        }

        let merged = temp_path(&file.path, "merge");
        let merge_result = async {
            let mut output = tokio::fs::File::create(&merged).await?;
            for chunk in &chunks {
                let part = parts.join(format!("{}.part", chunk.index));
                let mut input = tokio::fs::File::open(&part).await?;
                tokio::io::copy(&mut input, &mut output).await?;
            }
            output.flush().await?;
            output.sync_all().await?;
            Ok::<_, std::io::Error>(())
        }
        .await;
        let _ = tokio::fs::remove_dir_all(&parts).await;
        merge_result?;
        replace_file(&merged, &file.path).await
    }

    async fn download_chunk(
        &self,
        chunk: Chunk,
        pool: &Mutex<SourcePool>,
        parts: &Path,
        tracker: &ProgressTracker<'_>,
    ) -> Result<(), Error> {
        let expected = chunk.end - chunk.start + 1;
        let mut last_error = None;

        for attempt in 0..=self.config.retry {
            let picked = pool.lock().unwrap().pick();
            let Some((index, url)) = picked else {
                // Every source is cooling down or disabled. Wait for the
                // shortest cooldown instead of failing immediately.
                let cooldown = pool.lock().unwrap().soonest_cooldown();
                if let Some(wait) = cooldown {
                    tokio::time::sleep(wait.min(Duration::from_secs(10))).await;
                    continue;
                }
                break;
            };

            match self
                .fetch_range(&url, chunk.start, chunk.end, tracker)
                .await
            {
                Ok((bytes, speed)) => {
                    pool.lock().unwrap().release_success(index);
                    self.health.lock().unwrap().record_success(&url, speed);
                    if bytes.len() as u64 != expected {
                        last_error = Some(Error::Other(format!(
                            "short range read: expected {expected}, got {}",
                            bytes.len()
                        )));
                        continue;
                    }
                    let part = parts.join(format!("{}.part", chunk.index));
                    tokio::fs::write(&part, &bytes).await?;
                    return Ok(());
                }
                Err(error @ Error::RateLimited(wait)) => {
                    // Do not punish a mirror for rate-limiting us; cool it down
                    // and let another source take over. The backoff grows when
                    // the server does not send `Retry-After`.
                    let wait = rate_limit_wait(wait, attempt);
                    pool.lock().unwrap().release_rate_limited(index, wait);
                    self.health.lock().unwrap().record_rate_limited(&url, wait);
                    tokio::time::sleep(wait).await;
                    last_error = Some(error);
                }
                Err(error) => {
                    pool.lock().unwrap().release_failure(index);
                    self.health.lock().unwrap().record_failure(&url);
                    if matches!(error, Error::RangeUnsupported) {
                        return Err(error);
                    }
                    last_error = Some(error);
                }
            }

            if attempt < self.config.retry {
                tokio::time::sleep(Duration::from_millis(200 * (attempt as u64 + 1))).await;
            }
        }

        Err(last_error
            .unwrap_or_else(|| Error::Other(format!("no usable source for chunk {}", chunk.index))))
    }

    async fn fetch_range(
        &self,
        url: &str,
        start: u64,
        end: u64,
        tracker: &ProgressTracker<'_>,
    ) -> Result<(Vec<u8>, f64), Error> {
        let expected = end - start + 1;
        // Bound the wait for response *headers* too. Without this, a host that
        // accepts the TCP connection but never answers would hold the chunk for
        // the full `request_timeout` (minutes).
        let response = tokio::time::timeout(
            self.config.connect_timeout,
            self.client
                .get(url)
                .header(RANGE, format!("bytes={start}-{end}"))
                .send(),
        )
        .await
        .map_err(|_| {
            Error::Stalled(format!(
                "{url}: no response headers for {:?}",
                self.config.connect_timeout
            ))
        })??;

        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE {
            let wait = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            return Err(Error::RateLimited(wait));
        }
        if status == StatusCode::OK {
            return Err(Error::RangeUnsupported);
        }
        if status == StatusCode::RANGE_NOT_SATISFIABLE {
            // Usually means the metadata size was too large; a single stream
            // still gets the correct bytes.
            return Err(Error::RangeUnsupported);
        }
        let response = response.error_for_status()?;
        if response.status() != StatusCode::PARTIAL_CONTENT {
            return Err(Error::RangeUnsupported);
        }

        let started = Instant::now();
        let mut data = Vec::with_capacity(expected.min(16 * 1024 * 1024) as usize);
        let mut stream = response.bytes_stream();

        loop {
            match tokio::time::timeout(self.config.idle_timeout, stream.next()).await {
                Err(_) => {
                    return Err(Error::Stalled(format!(
                        "{url}: no data for {:?}",
                        self.config.idle_timeout
                    )));
                }
                Ok(None) => break,
                Ok(Some(Ok(chunk))) => {
                    data.extend_from_slice(&chunk);
                    tracker.add(chunk.len() as u64);
                    if data.len() as u64 > expected {
                        return Err(Error::Other(
                            "source returned more data than requested".into(),
                        ));
                    }
                    let elapsed = started.elapsed();
                    if elapsed >= self.config.speed_grace {
                        let speed = data.len() as f64 / elapsed.as_secs_f64().max(0.001);
                        if (speed as u64) < self.config.min_speed {
                            return Err(Error::Stalled(format!(
                                "{url}: {:.0} B/s below minimum",
                                speed
                            )));
                        }
                    }
                }
                Ok(Some(Err(error))) => return Err(Error::from(error)),
            }
        }

        if data.len() as u64 != expected {
            return Err(Error::Other(format!(
                "short range read: expected {expected}, got {}",
                data.len()
            )));
        }
        let seconds = started.elapsed().as_secs_f64().max(0.001);
        let length = data.len() as f64;
        Ok((data, length / seconds))
    }

    async fn download_single(
        &self,
        urls: &[String],
        file: &ResolvedFile,
        tracker: &ProgressTracker<'_>,
    ) -> Result<(), Error> {
        let temp = temp_path(&file.path, "stream");
        let mut remaining: Vec<String> = urls.to_vec();
        let mut last_error = None;

        // Fast path: if a source has already been measured, try it alone first.
        // This avoids racing every mirror for each of the thousands of small
        // asset files while still keeping the dead-source failover below.
        if remaining.len() > 1 {
            let first = remaining[0].clone();
            if self.health.lock().unwrap().score(&first).is_some() {
                match self.try_url(&first, &temp, tracker).await {
                    Ok(speed) => {
                        self.health.lock().unwrap().record_success(&first, speed);
                        replace_file(&temp, &file.path).await?;
                        return Ok(());
                    }
                    Err(Error::RateLimited(wait)) => {
                        self.health
                            .lock()
                            .unwrap()
                            .record_rate_limited(&first, rate_limit_wait(wait, 0));
                        last_error = Some(Error::RateLimited(wait));
                    }
                    Err(error) => {
                        self.health.lock().unwrap().record_failure(&first);
                        last_error = Some(error);
                    }
                }
                remaining.remove(0);
                let _ = tokio::fs::remove_file(&temp).await;
            }
        }

        let mut rate_limit_retries = 0;
        while !remaining.is_empty() {
            // Race the first response so a dead mirror cannot hold up the file.
            let (url, response) = match self.race_response(&remaining).await {
                Ok(value) => value,
                Err(error @ Error::RateLimited(wait)) => {
                    if rate_limit_retries < 6 {
                        rate_limit_retries += 1;
                        let wait = rate_limit_wait(wait, rate_limit_retries);
                        {
                            let mut health = self.health.lock().unwrap();
                            for candidate in &remaining {
                                health.record_rate_limited(candidate, wait);
                            }
                        }
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                    last_error = Some(error);
                    break;
                }
                Err(error) => {
                    last_error = Some(error);
                    break;
                }
            };
            remaining.retain(|candidate| candidate != &url);

            match self.stream_to_file(&url, response, &temp, tracker).await {
                Ok(speed) => {
                    self.health.lock().unwrap().record_success(&url, speed);
                    replace_file(&temp, &file.path).await?;
                    return Ok(());
                }
                Err(error) => {
                    self.health.lock().unwrap().record_failure(&url);
                    let _ = tokio::fs::remove_file(&temp).await;
                    last_error = Some(error);
                }
            }
        }

        Err(last_error.unwrap_or_else(|| Error::Other("no usable download source".into())))
    }

    async fn try_url(
        &self,
        url: &str,
        temp: &Path,
        tracker: &ProgressTracker<'_>,
    ) -> Result<f64, Error> {
        let response =
            tokio::time::timeout(self.config.connect_timeout, self.client.get(url).send())
                .await
                .map_err(|_| {
                    Error::Stalled(format!(
                        "{url}: no response headers for {:?}",
                        self.config.connect_timeout
                    ))
                })??;

        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE {
            let wait = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            return Err(Error::RateLimited(wait));
        }
        let response = response.error_for_status()?;
        self.stream_to_file(url, response, temp, tracker).await
    }

    async fn race_response(&self, urls: &[String]) -> Result<(String, reqwest::Response), Error> {
        let mut futures = FuturesUnordered::new();
        for url in urls {
            let url = url.clone();
            let client = self.client.clone();
            let timeout = self.config.connect_timeout;
            futures.push(async move {
                let result = tokio::time::timeout(timeout, client.get(&url).send()).await;
                (url, result)
            });
        }

        let mut last_error = None;
        while let Some((url, result)) = futures.next().await {
            match result {
                Ok(Ok(response)) if response.status().is_success() => {
                    return Ok((url, response));
                }
                Ok(Ok(response)) => {
                    let status = response.status();
                    if status == StatusCode::TOO_MANY_REQUESTS
                        || status == StatusCode::SERVICE_UNAVAILABLE
                    {
                        let wait = response
                            .headers()
                            .get(RETRY_AFTER)
                            .and_then(|value| value.to_str().ok())
                            .and_then(|value| value.trim().parse::<u64>().ok())
                            .map(Duration::from_secs);
                        self.health
                            .lock()
                            .unwrap()
                            .record_rate_limited(&url, rate_limit_wait(wait, 0));
                        last_error = Some(Error::RateLimited(wait));
                    } else {
                        last_error = Some(Error::Other(format!("{url}: HTTP {status}")));
                    }
                }
                Ok(Err(error)) => last_error = Some(Error::from(error)),
                Err(_) => {
                    last_error = Some(Error::Other(format!(
                        "{url}: connect timeout after {:?}",
                        self.config.connect_timeout
                    )));
                }
            }
        }
        Err(last_error.unwrap_or_else(|| Error::Other("no usable download source".into())))
    }

    async fn stream_to_file(
        &self,
        url: &str,
        response: reqwest::Response,
        temp: &Path,
        tracker: &ProgressTracker<'_>,
    ) -> Result<f64, Error> {
        if let Some(total) = response.content_length() {
            tracker.set_total(total);
        }

        let started = Instant::now();
        let mut written = 0u64;
        let mut output = tokio::fs::File::create(temp).await?;
        let mut stream = response.bytes_stream();

        loop {
            match tokio::time::timeout(self.config.idle_timeout, stream.next()).await {
                Err(_) => {
                    return Err(Error::Stalled(format!(
                        "{url}: no data for {:?}",
                        self.config.idle_timeout
                    )));
                }
                Ok(None) => break,
                Ok(Some(Ok(chunk))) => {
                    output.write_all(&chunk).await?;
                    written += chunk.len() as u64;
                    tracker.add(chunk.len() as u64);
                    let elapsed = started.elapsed();
                    if elapsed >= self.config.speed_grace {
                        let speed = written as f64 / elapsed.as_secs_f64().max(0.001);
                        if (speed as u64) < self.config.min_speed {
                            return Err(Error::Stalled(format!(
                                "{url}: {:.0} B/s below minimum",
                                speed
                            )));
                        }
                    }
                }
                Ok(Some(Err(error))) => return Err(Error::from(error)),
            }
        }

        output.flush().await?;
        output.sync_all().await?;
        let seconds = started.elapsed().as_secs_f64().max(0.001);
        Ok(written as f64 / seconds)
    }
}

fn plan_chunks(size: u64, chunk_size: u64) -> Vec<Chunk> {
    let chunk_size = chunk_size.max(64 * 1024);
    let mut chunks = Vec::new();
    let mut start = 0u64;
    let mut index = 0usize;
    while start < size {
        let end = start.saturating_add(chunk_size - 1).min(size - 1);
        chunks.push(Chunk { index, start, end });
        index += 1;
        start = end + 1;
    }
    chunks
}

fn parts_dir(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".into());
    path.with_file_name(format!(".{name}.syncraft-parts-{}", Uuid::new_v4()))
}

fn temp_path(path: &Path, kind: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".into());
    path.with_file_name(format!(".{name}.syncraft-{kind}-{}", Uuid::new_v4()))
}

async fn replace_file(src: &Path, dst: &Path) -> Result<(), Error> {
    // Windows refuses to rename over an existing file.
    if tokio::fs::metadata(dst).await.is_ok() {
        let _ = tokio::fs::remove_file(dst).await;
    }
    match tokio::fs::rename(src, dst).await {
        Ok(()) => Ok(()),
        Err(_) => {
            tokio::fs::copy(src, dst).await?;
            let _ = tokio::fs::remove_file(src).await;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_cover_the_whole_file() {
        let chunks = plan_chunks(10 * 1024 * 1024 + 123, 1024 * 1024);
        assert_eq!(chunks.first().unwrap().start, 0);
        assert_eq!(chunks.last().unwrap().end, 10 * 1024 * 1024 + 122);
        for pair in chunks.windows(2) {
            assert_eq!(pair[0].end + 1, pair[1].start);
        }
        assert_eq!(chunks.len(), 11);
    }

    #[test]
    fn health_key_separates_content_classes() {
        assert_eq!(
            SourceHealth::key("https://bmclapi2.bangbang93.com/maven/a.jar"),
            "bmclapi2.bangbang93.com/maven"
        );
        assert_eq!(
            SourceHealth::key("https://bmclapi2.bangbang93.com/assets/ab/cd"),
            "bmclapi2.bangbang93.com/assets"
        );
    }

    #[test]
    fn source_pool_drops_failed_sources() {
        let mut pool = SourcePool::new(vec!["a".into(), "b".into()], 2);
        let (first, _) = pool.pick().unwrap();
        pool.release_failure(first);
        let (second, _) = pool.pick().unwrap();
        assert_ne!(first, second);
        pool.release_failure(second);
        // Both sources have failed once; each is retried once more.
        for _ in 0..2 {
            let (index, _) = pool.pick().unwrap();
            pool.release_failure(index);
        }
        assert!(pool.pick().is_none());
    }

    #[test]
    fn invalid_proxy_is_rejected() {
        let error = Downloader::new(DownloaderConfig {
            proxy: Some("://".into()),
            ..DownloaderConfig::default()
        })
        .err()
        .expect("invalid proxy must be rejected");
        assert!(error.to_string().contains("proxy"));
    }
}
