use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};

use chrono::{DateTime, Utc};
use futures_util::{future::join_all, StreamExt};
use reqwest::{
    header::{
        self, HeaderMap, ACCEPT_ENCODING, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE,
        IF_RANGE, RANGE,
    },
    Client, StatusCode,
};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, Manager};
#[cfg(any(test, feature = "test-tools"))]
use tokio::io::AsyncWriteExt;
use tokio::{
    fs,
    sync::RwLock,
    time::{interval, Duration},
};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;
mod browser_delivery;
mod browser_ranges;
mod grow;
mod mirrors;
mod plan;
mod prompt_pins;
mod remote_download;
mod remote_transport;
#[cfg(feature = "test-tools")]
pub(crate) mod trace;
mod writer;

macro_rules! transfer_span {
    ($task:ident.trace.as_deref(), $phase:ident, $work:expr) => {{
        let health_span = $task.health.guard(crate::health::Phase::$phase);
        #[cfg(feature = "test-tools")]
        let _trace_span = $task
            .trace
            .as_deref()
            .map(|trace| trace.guard(trace::Phase::$phase));
        let result = $work;
        health_span.observe(&result);
        result
    }};
    (health = $health:expr, $trace:expr, $phase:ident, $work:expr) => {{
        let health_span = $health.map(|health| health.guard(crate::health::Phase::$phase));
        #[cfg(feature = "test-tools")]
        let _trace_span = $trace.map(|trace| trace.guard(trace::Phase::$phase));
        let result = $work;
        if let Some(span) = health_span.as_ref() {
            span.observe(&result);
        }
        result
    }};
    ($trace:expr, $phase:ident, $work:expr) => {{
        #[cfg(feature = "test-tools")]
        let _trace_span = $trace.map(|trace| trace.guard(trace::Phase::$phase));
        $work
    }};
}

mod tail;
#[cfg(test)]
mod tail_tests;

use crate::model::{
    default_categories, default_queue_name, AddDownloadRequest, BatchDownloadError,
    BatchDownloadResult, BrowserRequestContext, DownloadRecord, DownloadSettings, DownloadStatus,
    EngineOverview, NetworkProxy, QueueRecord, SegmentProgress, WeeklyWindow,
};
use crate::organize::{self, OrganizeMode, OrganizeReport};
use crate::rate_limit::RateLimiter;
use crate::torrent::{
    TorrentCommitRequest, TorrentEngine, TorrentImportRequest, TorrentMetadata, TorrentSummary,
};
use serde_json::json;

const DOWNLOAD_EVENT: &str = "fetchrail://download-updated";
const SETTINGS_EVENT: &str = "fetchrail://settings-updated";
const STATE_FILE: &str = "downloads.json";
const SETTINGS_FILE: &str = "settings.json";

pub(crate) fn closed_app_has_prompt_room(data_dir: &Path) -> bool {
    let path = data_dir.join(SETTINGS_FILE);
    match std::fs::read(path) {
        Ok(bytes) => crate::state_store::decode(&bytes)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<DownloadSettings>(&bytes).ok())
            .is_some_and(|settings| settings.normalized().max_requests_per_origin > 1),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}
const QUEUES_FILE: &str = "queues.json";
const QUEUES_EVENT: &str = "fetchrail://queues-updated";
const REMOVED_EVENT: &str = "fetchrail://download-removed";
const MERGE_BUFFER_SIZE: usize = 8 * 1024 * 1024;
const TRANSFER_BUFFER_SIZE: usize = 1024 * 1024;
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(10);
/// The refusal of a capture whose prompt would exceed the waiting-prompt caps.
pub(crate) const PROMPTS_FULL: &str =
    "Too many files are waiting for confirmation. This one continues in the browser.";
/// A body silent this long is replaced like a slow peer, well before the read timeout.
const BODY_STALL: Duration = Duration::from_secs(15);

/// Test builds can time transport alone: FETCHRAIL_TEST_RECEIVE_MODE=memory in a test root.
fn transport_only_diagnostics() -> bool {
    cfg!(feature = "test-tools")
        && crate::platform::test_root().is_ok_and(|root| root.is_some())
        && std::env::var("FETCHRAIL_TEST_RECEIVE_MODE").is_ok_and(|v| v == "memory")
}

/// Attempts per range before it goes back on the queue.
const RANGE_ATTEMPTS: usize = 5;
/// Additional retry budget reserved for transient HTTP 429/503 cooldowns.
const MAX_RATE_LIMIT_ATTEMPTS: usize = 12;
/// How often an exhausted range goes back on the queue while other ranges are healthy.
const MAX_REQUEUES: u8 = 2;
const QUEUED_RANGE_BYTES: u64 = 64 * 1024 * 1024;

fn initial_checkpoint_interval(index: usize, workers: usize, range_bytes: u64) -> Duration {
    if range_bytes < 64 * 1024 * 1024 {
        return CHECKPOINT_INTERVAL;
    }
    let slots = workers.clamp(1, 32);
    CHECKPOINT_INTERVAL / slots as u32 * (slots - index % slots) as u32
}

pub(crate) fn download_client_builder() -> reqwest::ClientBuilder {
    let builder = Client::builder()
        .user_agent(concat!("Fetchrail/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(32)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(30))
        .tcp_nodelay(true)
        .http2_adaptive_window(false)
        .http2_initial_stream_window_size(16 * 1024 * 1024)
        .http2_initial_connection_window_size(32 * 1024 * 1024)
        .http2_max_frame_size(1024 * 1024)
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30));
    #[cfg(feature = "test-tools")]
    let builder = if crate::platform::test_root().is_ok_and(|root| root.is_some()) {
        trace::enable_h2_diagnostics();
        let mut builder = builder;
        if std::env::var("FETCHRAIL_TEST_HTTP2_WINDOW").is_ok_and(|v| v == "fixed") {
            builder = builder
                .http2_adaptive_window(false)
                .http2_initial_connection_window_size(16 * 1024 * 1024)
                .http2_initial_stream_window_size(16 * 1024 * 1024);
        } else if std::env::var("FETCHRAIL_TEST_HTTP2_WINDOW").is_ok_and(|v| v == "default") {
            builder = builder
                .http2_adaptive_window(false)
                .http2_initial_connection_window_size(None)
                .http2_initial_stream_window_size(None)
                .http2_max_frame_size(None);
        }
        if let Ok(value) = std::env::var("FETCHRAIL_TEST_RESOLVE") {
            let (host, address) = value.split_once('=').expect("Diagnostic host=IP required");
            let address = address
                .parse::<std::net::IpAddr>()
                .expect("Diagnostic IP required");
            builder = builder.resolve(host, std::net::SocketAddr::new(address, 0));
        }
        builder
    } else {
        builder
    };
    // All native HTTP clients (metadata, parallel range pools, retry clients
    // and browser handoffs) must take the same effective proxy. A previously
    // configured proxy never falls back to a direct client on failure.
    if let Some(proxy) = active_http_proxy()
        .read()
        .expect("HTTP proxy configuration poisoned")
        .clone()
    {
        // Clear environment/system bypass rules before attaching the explicit
        // proxy, so NO_PROXY cannot silently route selected hosts directly.
        builder.no_proxy().proxy(proxy)
    } else {
        builder
    }
}

fn active_http_proxy() -> &'static std::sync::RwLock<Option<reqwest::Proxy>> {
    static ACTIVE: std::sync::OnceLock<std::sync::RwLock<Option<reqwest::Proxy>>> =
        std::sync::OnceLock::new();
    ACTIVE.get_or_init(|| std::sync::RwLock::new(None))
}

fn validated_http_proxy(config: &NetworkProxy) -> Result<Option<reqwest::Proxy>, String> {
    let endpoint = config.endpoint()?;
    endpoint
        .map(|endpoint| {
            reqwest::Proxy::all(endpoint)
                .map_err(|_| "HTTP proxy configuration is invalid.".to_string())
        })
        .transpose()
}

const GLOBAL_REQUESTS: usize = 64;
fn global_budget() -> &'static tokio::sync::Semaphore {
    static BUDGET: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    BUDGET.get_or_init(|| tokio::sync::Semaphore::new(GLOBAL_REQUESTS))
}

type Origins = Mutex<HashMap<String, Arc<crate::network::OriginGate>>>;
static ORIGINS: std::sync::OnceLock<Origins> = std::sync::OnceLock::new();
static ORIGIN_REQUEST_LIMIT: AtomicUsize = AtomicUsize::new(32);

fn set_origin_request_limit(limit: usize) {
    ORIGIN_REQUEST_LIMIT.store(limit.clamp(1, 32), Ordering::Release);
    if let Some(origins) = ORIGINS.get() {
        for origin in origins.lock().expect("origin budget poisoned").values() {
            origin.admission_changed();
        }
    }
}

fn origin_budget(url: &Url) -> Arc<crate::network::OriginGate> {
    let mut origins = ORIGINS
        .get_or_init(Mutex::default)
        .lock()
        .expect("origin budget poisoned");
    if origins.len() > 128 {
        origins.retain(|_, value| Arc::strong_count(value) > 1 || !value.idle());
    }
    let key = url.origin().ascii_serialization();
    if let Some(budget) = origins.get(&key).cloned() {
        return budget;
    }
    let budget = Arc::new(crate::network::OriginGate::new());
    origins.insert(key, budget.clone());
    budget
}

// Keep the final origin's admission permit until its response body has been consumed.
async fn send_admitted(
    client: &Client,
    request: reqwest::RequestBuilder,
    cancel: &CancellationToken,
    health: Option<&crate::health::Health>,
    #[cfg(feature = "test-tools")] trace: Option<&trace::Trace>,
) -> EngineResult<(
    reqwest::Response,
    crate::network::OriginPermit,
    tokio::sync::SemaphorePermit<'static>,
)> {
    send_admitted_with_pool(
        client,
        request,
        cancel,
        0,
        health,
        None,
        #[cfg(feature = "test-tools")]
        trace,
    )
    .await
}

async fn send_admitted_with_pool(
    client: &Client,
    request: reqwest::RequestBuilder,
    cancel: &CancellationToken,
    pool_index: usize,
    health: Option<&crate::health::Health>,
    prompt: Option<(&DownloadManager, &str)>,
    #[cfg(feature = "test-tools")] trace: Option<&trace::Trace>,
) -> EngineResult<(
    reqwest::Response,
    crate::network::OriginPermit,
    tokio::sync::SemaphorePermit<'static>,
)> {
    let mut request = request.build()?;
    let mut seen = HashSet::new();
    for _ in 0..=10 {
        let url = request.url().clone();
        if !matches!(url.scheme(), "http" | "https") || !seen.insert(url.clone()) {
            return Err(EngineError::Message(
                "Invalid or looping HTTP redirect.".into(),
            ));
        }
        let origin = origin_budget(&url);
        let permit = transfer_span!(
            health = health,
            trace,
            Origin,
            origin.acquire_current(&ORIGIN_REQUEST_LIMIT, cancel).await
        )
        .ok_or(EngineError::Cancelled)?;
        let global = transfer_span!(
            health = health,
            trace,
            Global,
            tokio::select! {
                permit = global_budget().acquire() => permit.map_err(|e| EngineError::Message(e.to_string())),
                _ = cancel.cancelled() => Err(EngineError::Cancelled),
            }
        )?;
        let replay = request
            .try_clone()
            .ok_or_else(|| EngineError::Message("HTTP request cannot be replayed.".into()))?;
        let response = transfer_span!(
            health = health,
            trace,
            Headers,
            tokio::select! {
                response = client.execute(request) => response.map_err(EngineError::from),
                _ = cancel.cancelled() => Err(EngineError::Cancelled),
            }
        )?;
        if let Some(health) = health {
            let http_info = response
                .extensions()
                .get::<hyper_util::client::legacy::connect::HttpInfo>();
            let local_addr = http_info.map(|info| info.local_addr());
            let remote_addr = http_info
                .map(|info| info.remote_addr())
                .or_else(|| response.remote_addr());
            health.protocol(response.version());
            health.response_identity(pool_index, remote_addr);
            health.response_socket(local_addr, remote_addr);
        }
        if !matches!(
            response.status(),
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            return Ok((response, permit, global));
        }
        let next = response
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| EngineError::Message("HTTP redirect has no valid Location.".into()))?;
        let next = url.join(next)?;
        request = replay;
        if url.origin() != next.origin() {
            if let Some((manager, key)) = prompt {
                if matches!(next.scheme(), "http" | "https")
                    && !manager.reserve_prompt_for_url(key, &next, true).await
                {
                    return Err(EngineError::Message(PROMPTS_FULL.into()));
                }
            }
        }
        if url.origin() != next.origin() || (url.scheme() == "https" && next.scheme() == "http") {
            for name in [
                header::COOKIE,
                header::AUTHORIZATION,
                header::PROXY_AUTHORIZATION,
                header::ORIGIN,
                header::REFERER,
            ] {
                request.headers_mut().remove(name);
            }
        }
        *request.url_mut() = next;
        // No permit from a previous hop is held while admitting the next origin.
        drop(response);
        drop(permit);
        drop(global);
    }
    Err(EngineError::Message("Too many HTTP redirects.".into()))
}

pub(crate) fn retry_after(headers: &HeaderMap, now: DateTime<Utc>) -> Option<Duration> {
    let value = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    let duration = if let Ok(seconds) = value.parse::<u64>() {
        Duration::from_secs(seconds)
    } else {
        (DateTime::parse_from_rfc2822(value)
            .ok()?
            .with_timezone(&Utc)
            - now)
            .to_std()
            .unwrap_or_default()
    };
    Some(duration.max(Duration::from_millis(250)))
}

/// Exponential delay before retry `attempt` (0-based), with up to 255 ms of
/// jitter so connections that failed together do not retry together. Capped
/// at 10 s so a long mirror budget never sleeps for minutes.
fn retry_backoff(attempt: usize) -> Duration {
    Duration::from_millis(
        (500u64 << attempt.min(5)).min(10_000) + u64::from(Uuid::new_v4().as_bytes()[0]),
    )
}

fn validate_transfer_encoding(headers: &HeaderMap) -> EngineResult<()> {
    if headers
        .get_all(header::CONTENT_ENCODING)
        .iter()
        .any(|value| {
            value
                .to_str()
                .map_or(true, |value| !value.trim().eq_ignore_ascii_case("identity"))
        })
    {
        return Err(EngineError::Message("Server encoded the download despite requesting identity bytes. File was not published.".into()));
    }
    Ok(())
}

fn normalize_sha256(value: Option<&str>) -> Result<Option<String>, String> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Expected SHA-256 must contain exactly 64 hexadecimal characters.".into());
    }
    Ok(Some(value.to_ascii_lowercase()))
}

#[derive(Debug, thiserror::Error)]
enum EngineError {
    #[error("request failed: {0}")]
    Request(reqwest::Error),
    #[error("file operation failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid URL: {0}")]
    Url(#[from] url::ParseError),
    #[error("server did not honor byte-range requests")]
    RangeUnsupported,
    #[error("Server returned HTTP {0}.")]
    Http(StatusCode),
    #[error("Server returned HTTP {status} (retry after {delay:?}).")]
    RetryAfter { status: StatusCode, delay: Duration },
    #[error("download was cancelled")]
    Cancelled,
    #[error("A receiving connection stalled; resuming its verified range.")]
    Slow(u64),
    #[error("Server ended a range before all requested bytes arrived.")]
    Incomplete,
    #[error("{1}")]
    Observed(crate::health::Cause, &'static str),
    #[error("{0}")]
    Message(String),
}

impl EngineError {
    fn health_cause(&self, phase: Option<crate::health::Phase>) -> crate::health::Cause {
        use crate::health::{Cause as C, Phase as P};
        match self {
            Self::Observed(cause, _) => *cause,
            Self::Cancelled => C::Cancelled,
            Self::Slow(_) => C::SlowPeer,
            Self::Incomplete => C::BodyIncomplete,
            Self::RangeUnsupported => C::RangeIgnored,
            Self::Request(e) if e.is_timeout() => C::Timeout,
            Self::Request(e) if e.is_connect() => C::DnsOrConnect,
            Self::Request(e) if e.is_body() || e.is_decode() => C::BodyIncomplete,
            Self::Request(_) => C::Request,
            Self::Http(s) | Self::RetryAfter { status: s, .. }
                if *s == StatusCode::TOO_MANY_REQUESTS =>
            {
                C::Http429
            }
            Self::Http(s) | Self::RetryAfter { status: s, .. }
                if *s == StatusCode::SERVICE_UNAVAILABLE =>
            {
                C::Http503
            }
            Self::Http(s) if s.is_client_error() => C::Http4xx,
            Self::Http(s) if s.is_server_error() => C::Http5xx,
            _ if phase == Some(P::Catalog) => C::Catalog,
            _ if matches!(
                phase,
                Some(
                    P::Attachment
                        | P::AttachmentSetup
                        | P::AttachmentSave
                        | P::AttachmentAdsOpen
                        | P::AttachmentAdsWrite
                        | P::AttachmentAdsSync
                )
            ) =>
            {
                C::Attachment
            }
            Self::Io(_) => C::Disk,
            _ => C::Unknown,
        }
    }
}

type EngineResult<T> = Result<T, EngineError>;
impl From<reqwest::Error> for EngineError {
    fn from(error: reqwest::Error) -> Self {
        Self::Request(error.without_url())
    }
}

fn failure_category(error: &EngineError) -> (&'static str, bool) {
    match error {
        EngineError::Request(e) => (
            "transient_network",
            e.is_timeout() || e.is_connect() || e.is_body(),
        ),
        EngineError::RetryAfter { .. } => ("rate_limited", true),
        EngineError::Http(s) if matches!(*s, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
            ("auth_required", false)
        }
        EngineError::Http(s) => (
            "http_error",
            s.is_server_error()
                || matches!(
                    *s,
                    StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
                ),
        ),
        EngineError::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            ("permission_denied", false)
        }
        EngineError::Io(e) if matches!(e.raw_os_error(), Some(28 | 112)) => ("disk_full", false),
        EngineError::Slow(_) | EngineError::Incomplete => ("transient_network", true),
        EngineError::RangeUnsupported => ("range_unsupported", false),
        EngineError::Observed(crate::health::Cause::Integrity, _) => ("checksum_failed", false),
        EngineError::Observed(
            crate::health::Cause::SourceChanged | crate::health::Cause::RangeInvalid,
            _,
        ) => ("resource_changed", false),
        EngineError::Message(e) if e.contains("checksum") || e.contains("SHA-256") => {
            ("checksum_failed", false)
        }
        EngineError::Message(e)
            if e.contains("changed")
                || e.contains("Content-Range")
                || e.contains("representation") =>
        {
            ("resource_changed", false)
        }
        EngineError::Message(e)
            if e.contains("path") || e.contains("reparse") || e.contains("symlink") =>
        {
            ("unsafe_path", false)
        }
        _ => ("transfer_failed", false),
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ProbeResult {
    total_bytes: Option<u64>,
    accepts_ranges: bool,
    pub(crate) suggested_file_name: Option<String>,
    validator: Option<Validator>,
    final_url: Option<Url>,
}

/// How long a manual start's first GET may take before a HEAD asks too.
const HEAD_AFTER: Duration = Duration::from_millis(120);

type VerifiedResponse = (
    reqwest::Response,
    crate::network::OriginPermit,
    tokio::sync::SemaphorePermit<'static>,
);
pub(crate) struct BrowserVerification {
    pub(crate) probe: ProbeResult,
    response: VerifiedResponse,
}

fn transfer_request_url<'a>(
    original: &'a Url,
    probe: &'a ProbeResult,
    context: Option<&BrowserRequestContext>,
) -> &'a Url {
    // Reuse only anonymous routes. An intermediate cross-origin hop may have
    // stripped credentials even when the final origin equals the first one;
    // comparing just those two origins cannot safely reconstruct that history.
    let anonymous = context.is_none_or(|context| {
        context.cookie.is_none()
            && context.authorization.is_none()
            && context.origin.is_none()
            && context.referer.is_none()
    });
    probe
        .final_url
        .as_ref()
        .filter(|final_url| {
            anonymous
                && original.username().is_empty()
                && original.password().is_none()
                && final_url.username().is_empty()
                && final_url.password().is_none()
        })
        .unwrap_or(original)
}

#[derive(Clone, Copy)]
enum PeerRecovery {
    Disabled,
    Peers,
    Replacement(u64),
    ObserveOnly(u64),
}

#[derive(Default)]
struct SlowProgress {
    best_rate: f64,
    previous_rate: f64,
    slow_windows: usize,
}

impl SlowProgress {
    fn observe(&mut self, bytes: u64, elapsed: Duration, body_wait: Duration, peer: u64) -> bool {
        // A slow local writer/checkpoint is not evidence against the response.
        // Keep wall-time rate baselines: body-only rates can be inflated when
        // buffered data is consumed immediately after a local write unblocks.
        if elapsed.saturating_sub(body_wait) > elapsed / 2 {
            self.previous_rate = 0.0;
            self.slow_windows = 0;
            return false;
        }
        let slow = crate::network::slow_progress(
            bytes,
            elapsed,
            &mut self.best_rate,
            &mut self.previous_rate,
            peer,
        );
        self.slow_windows = if slow { self.slow_windows + 1 } else { 0 };
        self.slow_windows >= 2
    }
}

/// A strong ETag (stored quoted) or, under RFC 9110 §8.8.2.2 and Chrome's
/// `HasStrongValidators`, a Last-Modified date at least 60 s older than the
/// response Date (stored as the HTTP-date, never quoted). A date proves less
/// than an ETag, so every range response repeats the comparison and the exact
/// Content-Range checks instead of trusting a date-based If-Range.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub(crate) struct Validator(String);
impl Validator {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
    fn is_etag(&self) -> bool {
        self.0.starts_with('"')
    }
    /// Only an entity tag is sent as If-Range; some servers mishandle date-based
    /// If-Range by answering 200 and would silently disable ranges.
    pub(crate) fn if_range(&self) -> Option<&str> {
        self.is_etag().then_some(self.as_str())
    }
    /// Compare like with like, so one edge adding an ETag cannot hide or fake a change.
    pub(crate) fn matches(&self, headers: &HeaderMap) -> bool {
        if self.is_etag() {
            strong_etag(headers).as_ref() == Some(self)
        } else {
            http_date(headers, header::LAST_MODIFIED).is_some_and(|value| {
                DateTime::parse_from_rfc2822(&self.0).is_ok_and(|saved| saved == value)
            })
        }
    }
}
impl From<&str> for Validator {
    fn from(value: &str) -> Self {
        Self(value.into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ByteRange {
    start: u64,
    end: u64,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PartManifest {
    total_bytes: Option<u64>,
    ranges: Vec<ByteRange>,
    validator: Option<Validator>,
    #[serde(default)]
    version: u8,
    #[serde(default)]
    final_url_sha256: Option<String>,
    accepts_ranges: bool,
    #[serde(default)]
    shared_staging: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PartCheckpoint {
    bytes: u64,
    sha256: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct MergeCheckpoint {
    file_name: String,
    total: u64,
    fingerprint: String,
    expected_sha256: Option<String>,
    #[serde(default)]
    identity: Option<FileIdentity>,
}

/// Longest file name kept, in bytes. The hidden assembly name adds up to 107
/// bytes to it, and file systems refuse any name longer than 255.
const MAX_FILE_NAME_BYTES: usize = 140;

fn short_extension(name: &str) -> Option<&str> {
    Path::new(name)
        .extension()?
        .to_str()
        .filter(|extension| extension.len() <= 16)
}

fn private_assembly_suffix(name: &str) -> String {
    short_extension(name)
        .map(|extension| format!(".fetchrail-part.{extension}"))
        .unwrap_or_else(|| ".fetchrail-part".into())
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct FileIdentity {
    volume: u64,
    file: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct PublicationJournal {
    version: u8,
    id: Uuid,
    destination: PathBuf,
    total: u64,
    manifest_sha256: String,
    sha256: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    range_sha256: Vec<String>,
    identity: FileIdentity,
    published: bool,
}

fn file_fingerprint(
    path: &Path,
    cancel: &CancellationToken,
) -> std::io::Result<(FileIdentity, u64, String)> {
    let (identity, len, file) = open_publication_file(path)?;
    let digest = crate::integrity::sha256_reader(file, cancel)?;
    Ok((identity, len, digest))
}

// Obtain stable file identity with the same path checks used by the full hash pass.
fn open_publication_file(path: &Path) -> std::io::Result<(FileIdentity, u64, std::fs::File)> {
    open_publication_file_with_access(path, PublicationAccess::Inspect)
}
#[derive(Clone, Copy)]
enum PublicationAccess {
    Inspect,
    Verify,
    Publish,
    ConcurrentRead,
    #[cfg(windows)]
    Observe,
}
fn open_publication_file_with_access(
    path: &Path,
    access: PublicationAccess,
) -> std::io::Result<(FileIdentity, u64, std::fs::File)> {
    for ancestor in path.ancestors() {
        let metadata = std::fs::symlink_metadata(ancestor)?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return Err(std::io::Error::other("Publication path is a reparse point"));
            }
        }
        if metadata.file_type().is_symlink() {
            return Err(std::io::Error::other("Publication path is a symlink"));
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const SEQUENTIAL: u32 = windows::Win32::Storage::FileSystem::FILE_FLAG_SEQUENTIAL_SCAN.0;
        options.custom_flags(0x00200000 | SEQUENTIAL);
        match access {
            PublicationAccess::Observe => {
                options.share_mode(7).custom_flags(0x40000000 | 0x00200000);
            }
            PublicationAccess::Inspect => {}
            PublicationAccess::Verify => {
                options.share_mode(0x00000001);
            }
            PublicationAccess::ConcurrentRead => {
                // Share scanner access during observation and the protected handle during publication.
                options.share_mode(0x00000001 | 0x00000002 | 0x00000004);
            }
            PublicationAccess::Publish => {
                options
                    .access_mode(0x80000000 | 0x40000000 | 0x00010000)
                    .share_mode(0x00000001);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = access;
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::other("Publication is not a regular file"));
    }
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        FileIdentity {
            volume: metadata.dev(),
            file: metadata.ino(),
        }
    };
    #[cfg(windows)]
    let identity = {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION},
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
            .map_err(std::io::Error::other)?;
        if info.dwFileAttributes & 0x400 != 0 {
            return Err(std::io::Error::other("Publication is a reparse point"));
        }
        FileIdentity {
            volume: info.dwVolumeSerialNumber as u64,
            file: ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
        }
    };
    Ok((identity, metadata.len(), file))
}

// A failed attachment check intentionally retains the assembled file for retry.
// Removal may retire only that checkpoint-owned file, never a filename sweep.
// The caller holds dispatch and has established that all task workers stopped.
fn remove_prepared_output(part_dir: &Path, record: &DownloadRecord) -> std::io::Result<()> {
    fn bounded_proof(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
        let (_, length, file) = open_publication_file_with_access(path, PublicationAccess::Verify)?;
        if length > limit {
            return Err(std::io::Error::other(
                "Prepared-output checkpoint exceeds its size limit",
            ));
        }
        let mut bytes = Vec::with_capacity(length as usize);
        file.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(std::io::Error::other(
                "Prepared-output checkpoint exceeds its size limit",
            ));
        }
        Ok(bytes)
    }
    let bytes = match bounded_proof(&part_dir.join("merge.json"), 64 * 1024) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let checkpoint: MergeCheckpoint = serde_json::from_slice(&bytes)
        .map_err(|_| std::io::Error::other("Prepared-output checkpoint is damaged"))?;
    let destination = Path::new(&record.destination);
    let parent = destination
        .parent()
        .filter(|_| destination.is_absolute())
        .ok_or_else(|| std::io::Error::other("Prepared-output destination is invalid"))?;
    let name = destination
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| std::io::Error::other("Prepared-output filename is invalid"))?;
    if !owned_assembly_name(&checkpoint.file_name, name, record.id)
        || checkpoint.total != record.total_bytes.unwrap_or(record.downloaded_bytes)
        || checkpoint.expected_sha256 != record.expected_sha256
    {
        return Err(std::io::Error::other(
            "Prepared-output checkpoint does not match this download's ownership",
        ));
    }
    let candidate = parent.join(&checkpoint.file_name);
    let (identity, length, file) =
        match open_publication_file_with_access(&candidate, PublicationAccess::Publish) {
            Ok(opened) => opened,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
    let manifest = bounded_proof(&part_dir.join("transfer.json"), 1024 * 1024)?;
    if checkpoint.fingerprint != format!("{:x}", Sha256::digest(&manifest)) {
        return Err(std::io::Error::other(
            "Prepared-output checkpoint does not match the saved transfer manifest",
        ));
    }
    if checkpoint.identity.as_ref() != Some(&identity) || length != checkpoint.total {
        return Err(std::io::Error::other(
            "Prepared output changed identity or length; the file was preserved",
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                FileDispositionInfo, SetFileInformationByHandle, FILE_DISPOSITION_INFO,
            },
        };
        // DELETE access and read-only sharing bind deletion to the same checked
        // file. Reopening its pathname here would permit occupant substitution.
        let disposition = FILE_DISPOSITION_INFO {
            DeleteFile: true.into(),
        };
        unsafe {
            SetFileInformationByHandle(
                HANDLE(file.as_raw_handle()),
                FileDispositionInfo,
                (&disposition as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        }
        .map_err(std::io::Error::other)?;
        drop(file);
        Ok(())
    }
    #[cfg(not(windows))]
    {
        drop(file);
        Err(std::io::Error::other(
            "Automatic cleanup of a retained prepared file is unavailable on this platform. Resume the download, or remove its prepared file manually, then retry",
        ))
    }
}

async fn cleanup_prepared_output(part_dir: PathBuf, record: DownloadRecord) -> Result<(), String> {
    // Without hard links the prepared output is the staging file itself: put it back first.
    restore_moved_stage(&part_dir, record.id).await.map_err(|error| format!("Could not return the prepared output to staging: {error}. The download and recovery checkpoints were kept; resolve the error and retry."))?;
    tokio::task::spawn_blocking(move || remove_prepared_output(&part_dir, &record))
        .await
        .map_err(|_| "Prepared-output cleanup did not finish. The download and recovery checkpoints were kept; retry the operation.".to_string())?
        .map_err(|error| format!("Could not remove the prepared output: {error}. The download and recovery checkpoints were kept; resolve the error and retry."))
}

// A version-2 journal commits the hashes calculated while receiving each verified
// range. Both post-scan publication and crash recovery re-read their contents.
// Version-1 publications retain their original full-file hash.
#[cfg(test)]
fn journal_file_matches(
    path: &Path,
    journal: &PublicationJournal,
    manifest_bytes: &[u8],
    expected_sha256: Option<&str>,
) -> EngineResult<bool> {
    Ok(journal_verified_file(path, journal, manifest_bytes, expected_sha256, false)?.is_some())
}
fn journal_verified_file(
    path: &Path,
    journal: &PublicationJournal,
    manifest_bytes: &[u8],
    expected_sha256: Option<&str>,
    publishing: bool,
) -> EngineResult<Option<std::fs::File>> {
    let (identity, length, file) = open_publication_file_with_access(
        path,
        if publishing {
            PublicationAccess::Publish
        } else {
            PublicationAccess::Verify
        },
    )?;
    if identity != journal.identity || length != journal.total {
        return Ok(None);
    }
    let cancel = CancellationToken::new();
    let valid = match journal.version {
        1 if journal.range_sha256.is_empty() && journal.sha256.len() == 64 => {
            let digest = crate::integrity::sha256_reader(file.try_clone()?, &cancel)?;
            digest == journal.sha256 && expected_sha256.is_none_or(|expected| expected == digest)
        }
        2 if journal.sha256.is_empty() && expected_sha256.is_none() => committed_ranges_match(
            file.try_clone()?,
            path,
            &identity,
            journal.total,
            manifest_bytes,
            &journal.range_sha256,
            &cancel,
        )?,
        _ => false,
    };
    Ok(valid.then_some(file))
}

fn range_hashes_match(
    mut file: std::fs::File,
    path: &Path,
    identity: &FileIdentity,
    ranges: &[ByteRange],
    hashes: &[String],
    cancel: &CancellationToken,
    workers: usize,
) -> EngineResult<bool> {
    let total = ranges
        .last()
        .and_then(|range| range.end.checked_add(1))
        .ok_or_else(|| EngineError::Message("Invalid committed range length.".into()))?;
    let check =
        |worker_file: &mut std::fs::File, index: usize, buffer: &mut [u8]| -> EngineResult<bool> {
            use std::io::{Seek, SeekFrom};
            let range = &ranges[index];
            worker_file.seek(SeekFrom::Start(range.start))?;
            let mut bounded = (&mut *worker_file).take(range.len());
            let actual = crate::integrity::sha256_reader_direct(&mut bounded, cancel, buffer)?;
            Ok(bounded.limit() == 0 && actual == hashes[index])
        };
    if workers <= 1 {
        let lane = crate::integrity::verification_lane(cancel)?;
        let mut buffer = vec![0u8; 512 * 1024];
        for index in 0..ranges.len() {
            if total >= 16 * 1024 * 1024 {
                use std::io::{Seek, SeekFrom};
                let range = &ranges[index];
                file.seek(SeekFrom::Start(range.start))?;
                let mut bounded = (&mut file).take(range.len());
                let actual = crate::integrity::sha256_reader_in_lane(&mut bounded, cancel, &lane)?;
                if bounded.limit() != 0 || actual != hashes[index] {
                    return Ok(false);
                }
            } else if !check(&mut file, index, &mut buffer)? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    // Windows cloned handles share their seek cursor, including seek_read. Instead
    // reopen one independent, identity-checked read handle per worker while the
    // publication handle or scan notification covers the independent read lanes.
    // Reuse a single L2-hot 512 KiB buffer per worker with zero per-range thread spawns.
    let _protected_file = file;
    let next = AtomicUsize::new(0);
    let rejected = AtomicBool::new(false);
    let results = std::thread::scope(|scope| {
        let next = &next;
        let rejected = &rejected;
        let check = &check;
        let threads = (0..workers.min(ranges.len()))
            .map(|_| {
                // Acquire and spawn together: never park an unbounded set of OS
                // workers, and never reserve the entire budget before starting work.
                let lane = crate::integrity::verification_lane(cancel)?;
                Ok::<_, EngineError>(scope.spawn(move || -> EngineResult<bool> {
                    let _lane = lane;
                    let (worker_identity, worker_length, mut worker_file) =
                        open_publication_file_with_access(path, PublicationAccess::ConcurrentRead)
                            .inspect_err(|_| rejected.store(true, Ordering::Release))?;
                    if worker_identity != *identity || worker_length != total {
                        rejected.store(true, Ordering::Release);
                        return Ok(false);
                    }
                    let mut buffer = vec![0u8; 512 * 1024];
                    while !rejected.load(Ordering::Acquire) {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index >= ranges.len() {
                            return Ok(true);
                        }
                        let valid =
                            check(&mut worker_file, index, &mut buffer).inspect_err(|_| {
                                rejected.store(true, Ordering::Release);
                            })?;
                        if !valid {
                            rejected.store(true, Ordering::Release);
                            return Ok(false);
                        }
                    }
                    Ok(false)
                }))
            })
            .collect::<EngineResult<Vec<_>>>()?;
        Ok::<_, EngineError>(
            threads
                .into_iter()
                .map(|thread| thread.join())
                .collect::<Vec<_>>(),
        )
    })?;
    let mut matches = true;
    for result in results {
        matches &= result.map_err(|_| {
            EngineError::Message("Integrity verification worker panicked.".into())
        })??;
    }
    Ok(matches)
}

fn postscan_verification_workers(total: u64, parallelism: usize) -> usize {
    // Each worker reuses one L2-hot 512 KiB buffer directly, so scaling across
    // all cores up to 16 stays cheap in memory while saturating SHA-NI and NVMe.
    let cap = if total >= 128 * 1024 * 1024 {
        16
    } else if total >= 32 * 1024 * 1024 {
        8
    } else if total >= 4 * 1024 * 1024 {
        4
    } else {
        1
    };
    parallelism.max(1).min(cap)
}

fn committed_ranges_match(
    file: std::fs::File,
    path: &Path,
    identity: &FileIdentity,
    total: u64,
    manifest_bytes: &[u8],
    hashes: &[String],
    cancel: &CancellationToken,
) -> EngineResult<bool> {
    let manifest: PartManifest = serde_json::from_slice(manifest_bytes).map_err(|_| {
        EngineError::Message("Saved transfer layout is damaged; staging was preserved.".into())
    })?;
    if !manifest.shared_staging
        || !manifest.accepts_ranges
        || manifest.validator.is_none()
        || !valid_manifest_ranges(&manifest, total)
        || manifest.final_url_sha256.is_none()
        || manifest.total_bytes != Some(total)
        || manifest.ranges.len() < 2
        || hashes.len() != manifest.ranges.len()
        || hashes
            .iter()
            .any(|hash| hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Ok(false);
    }
    // Tune bounded postscan parallelism with measured, optimized local hashing.
    let workers = postscan_verification_workers(
        total,
        std::thread::available_parallelism()
            .map(|cores| cores.get())
            .unwrap_or(1),
    );
    range_hashes_match(
        file,
        path,
        identity,
        &manifest.ranges,
        hashes,
        cancel,
        workers,
    )
}

struct VerifiedPublication {
    identity: FileIdentity,
    file: std::fs::File,
    sha256: String,
    range_sha256: Vec<String>,
}

fn verify_scanned_publication(
    path: &Path,
    expected_identity: &FileIdentity,
    total: u64,
    manifest_bytes: &[u8],
    complete_hashes: Option<Vec<String>>,
    expected_sha256: Option<&str>,
    cancel: &CancellationToken,
) -> EngineResult<VerifiedPublication> {
    let (identity, bytes, file) =
        open_publication_file_with_access(path, PublicationAccess::Publish)?;
    if identity != *expected_identity || bytes != total {
        return Err(EngineError::Message(
            "File changed during attachment processing; no file was published.".into(),
        ));
    }
    verify_publication_contents(
        file,
        identity,
        path,
        total,
        manifest_bytes,
        complete_hashes,
        expected_sha256,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
fn verify_publication_contents(
    file: std::fs::File,
    identity: FileIdentity,
    path: &Path,
    total: u64,
    manifest_bytes: &[u8],
    complete_hashes: Option<Vec<String>>,
    expected_sha256: Option<&str>,
    cancel: &CancellationToken,
) -> EngineResult<VerifiedPublication> {
    let (sha256, range_sha256) = if let Some(hashes) = complete_hashes {
        if !committed_ranges_match(
            file.try_clone()?,
            path,
            &identity,
            total,
            manifest_bytes,
            &hashes,
            cancel,
        )? {
            return Err(EngineError::Observed(
                crate::health::Cause::Integrity,
                "SHA-256 checksum mismatch after attachment processing. File was not published.",
            ));
        }
        (String::new(), hashes)
    } else {
        (
            crate::integrity::sha256_reader(file.try_clone()?, cancel)?,
            Vec::new(),
        )
    };
    if expected_sha256.is_some_and(|expected| expected != sha256) {
        return Err(EngineError::Observed(
            crate::health::Cause::Integrity,
            "SHA-256 checksum mismatch after attachment processing. File was not published.",
        ));
    }
    Ok(VerifiedPublication {
        identity,
        file,
        sha256,
        range_sha256,
    })
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn verify_during_attachment(
    path: &Path,
    expected_identity: &FileIdentity,
    total: u64,
    manifest_bytes: &[u8],
    complete_hashes: Option<Vec<String>>,
    expected_sha256: Option<&str>,
    cancel: &CancellationToken,
    health: Option<&crate::health::Health>,
    #[cfg(feature = "test-tools")] trace: Option<Arc<trace::Trace>>,
    scan: impl FnOnce() -> std::io::Result<()>,
) -> EngineResult<Option<VerifiedPublication>> {
    let Ok((identity, bytes, observed)) =
        open_publication_file_with_access(path, PublicationAccess::Observe)
    else {
        return Ok(None);
    };
    if identity != *expected_identity || bytes != total {
        return Ok(None);
    }
    let Some(watch) = crate::platform::ScanWatch::new(observed) else {
        return Ok(None);
    };
    let (identity, bytes, input) =
        open_publication_file_with_access(path, PublicationAccess::ConcurrentRead)?;
    if identity != *expected_identity || bytes != total {
        return Ok(None);
    }
    let hash_cancel = cancel.child_token();
    let hashes = complete_hashes.clone();
    let proof = std::thread::scope(|scope| -> EngineResult<VerifiedPublication> {
        let hash = scope.spawn(|| {
            transfer_span!(
                health = health,
                trace.as_deref(),
                Verify,
                verify_publication_contents(
                    input,
                    identity,
                    path,
                    total,
                    manifest_bytes,
                    hashes,
                    expected_sha256,
                    &hash_cancel
                )
            )
        });
        let scanned = transfer_span!(health = health, trace.as_deref(), Attachment, scan());
        if scanned.is_err() {
            hash_cancel.cancel();
        }
        let result = hash
            .join()
            .map_err(|_| EngineError::Message("Integrity worker panicked.".into()))?;
        scanned?;
        let (identity, bytes, protected) =
            open_publication_file_with_access(path, PublicationAccess::Publish)?;
        if identity != *expected_identity || bytes != total {
            return Err(EngineError::Message(
                "File changed during attachment processing; no file was published.".into(),
            ));
        }
        if cancel.is_cancelled() {
            return Err(EngineError::Cancelled);
        }
        if watch.unchanged() {
            let mut proof = result?;
            proof.file = protected;
            Ok(proof)
        } else {
            transfer_span!(
                health = health,
                trace.as_deref(),
                Verify,
                verify_publication_contents(
                    protected,
                    identity,
                    path,
                    total,
                    manifest_bytes,
                    complete_hashes,
                    expected_sha256,
                    cancel
                )
            )
        }
    })?;
    Ok(Some(proof))
}

#[cfg(test)]
async fn recover_publication(part_dir: &Path, record: &mut DownloadRecord) -> EngineResult<bool> {
    Ok(recover_verified_publication(part_dir, record)
        .await?
        .is_some())
}
async fn recover_verified_publication(
    part_dir: &Path,
    record: &mut DownloadRecord,
) -> EngineResult<Option<std::fs::File>> {
    let bytes = match fs::read(part_dir.join("publication.json")).await {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut journal: PublicationJournal = serde_json::from_slice(&bytes).map_err(|_| {
        EngineError::Message("Publication journal is damaged; staging was preserved.".into())
    })?;
    let manifest = fs::read(part_dir.join("transfer.json")).await?;
    if !matches!(journal.version, 1 | 2)
        || journal.id != record.id
        || journal.manifest_sha256 != format!("{:x}", Sha256::digest(&manifest))
        || !journal.destination.is_absolute()
        || journal.destination.parent() != Path::new(&record.destination).parent()
    {
        return Err(EngineError::Message(
            "Publication journal does not match this download; files were preserved.".into(),
        ));
    }
    let mut verified_file = None;
    if !fs::try_exists(&journal.destination).await? {
        if journal.published {
            return Err(EngineError::Message(
                "Published output is missing; staging was preserved for recovery.".into(),
            ));
        }
        let checkpoint: MergeCheckpoint = serde_json::from_slice(
            &fs::read(part_dir.join("merge.json")).await?,
        )
        .map_err(|_| {
            EngineError::Message(
                "Unpublished assembly checkpoint is damaged; staging was preserved.".into(),
            )
        })?;
        if !owned_assembly_name(&checkpoint.file_name, &record.file_name, record.id)
            || checkpoint.total != journal.total
            || checkpoint.fingerprint != journal.manifest_sha256
            || checkpoint.expected_sha256 != record.expected_sha256
            || checkpoint
                .identity
                .as_ref()
                .is_some_and(|identity| *identity != journal.identity)
        {
            return Err(EngineError::Message(
                "Unpublished assembly does not match its journal; files were preserved.".into(),
            ));
        }
        let temporary = journal
            .destination
            .parent()
            .unwrap()
            .join(checkpoint.file_name);
        let path = temporary.clone();
        let saved_journal = journal.clone();
        let saved_manifest = manifest.clone();
        let expected_sha256 = record.expected_sha256.clone();
        let valid = tokio::task::spawn_blocking(move || {
            journal_verified_file(
                &path,
                &saved_journal,
                &saved_manifest,
                expected_sha256.as_deref(),
                true,
            )
        })
        .await
        .map_err(|e| EngineError::Message(e.to_string()))??;
        let Some(file) = valid else {
            return Err(EngineError::Message(
                "Unpublished assembly changed; no file was published.".into(),
            ));
        };
        let destination = journal.destination.clone();
        verified_file = Some(
            tokio::task::spawn_blocking(move || {
                crate::platform::publish_verified_noreplace(
                    &file,
                    &temporary,
                    &destination,
                    None,
                    #[cfg(feature = "test-tools")]
                    None,
                )?;
                Ok::<_, std::io::Error>(file)
            })
            .await
            .map_err(|e| EngineError::Message(e.to_string()))??,
        );
        journal.published = true;
        write_staging_json(&part_dir.join("publication.json"), &journal).await?;
        // Recover the already-verified assembly without contacting an expired source URL.
    }
    if verified_file.is_none() {
        let path = journal.destination.clone();
        let saved_journal = journal.clone();
        let expected_sha256 = record.expected_sha256.clone();
        verified_file = tokio::task::spawn_blocking(move || {
            journal_verified_file(
                &path,
                &saved_journal,
                &manifest,
                expected_sha256.as_deref(),
                false,
            )
        })
        .await
        .map_err(|e| EngineError::Message(e.to_string()))??;
    }
    if verified_file.is_none() {
        return Err(EngineError::Message("Published file changed or belongs to another owner; no file was replaced. Inspect the preserved staging before retrying.".into()));
    }
    record.destination = journal.destination.to_string_lossy().into_owned();
    record.file_name = journal
        .destination
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    record.total_bytes = Some(journal.total);
    record.downloaded_bytes = journal.total;
    record.merged_bytes = journal.total;
    record.status = DownloadStatus::Completed;
    record.finished_at = Some(Utc::now());
    record.error = None;
    record.speed_bps = 0;
    record.eta_seconds = Some(0);
    record.segments.clear();
    Ok(verified_file)
}

impl ByteRange {
    fn len(self) -> u64 {
        self.end - self.start + 1
    }
}

/// Live byte counter for one connection, shared between its transfer and the progress reporter.
struct SegmentCounter {
    range: ByteRange,
    downloaded: AtomicU64,
    active: AtomicBool,
    waiting: AtomicBool,
    durable: AtomicU64,
}

type Segments = Arc<Vec<SegmentCounter>>;

fn current_segments(shared: &Mutex<Segments>) -> Segments {
    shared.lock().expect("segments mutex poisoned").clone()
}

fn segment_progress(segments: &[SegmentCounter], speeds: &[f64]) -> Vec<SegmentProgress> {
    segments
        .iter()
        .enumerate()
        .map(|(index, segment)| SegmentProgress {
            start: segment.range.start,
            length: (segment.range.end != u64::MAX).then(|| segment.range.len()),
            downloaded_bytes: segment.downloaded.load(Ordering::Relaxed),
            speed_bps: speeds.get(index).copied().unwrap_or(0.0).max(0.0) as u64,
            active: segment.active.load(Ordering::Relaxed),
            waiting: segment.waiting.load(Ordering::Relaxed),
        })
        .collect()
}

struct DownloadTask {
    #[cfg(test)]
    checkpoint_test_delay: Duration,
    #[cfg(feature = "test-tools")]
    trace: Option<Arc<trace::Trace>>,
    analytics_sample: Mutex<Option<crate::analytics::Sample>>,
    quality_sample: Mutex<Option<crate::quality::Sample>>,
    health: Arc<crate::health::Health>,
    record: RwLock<DownloadRecord>,
    paused: AtomicBool,
    power_resume: AtomicBool,
    cancelled: AtomicBool,
    cancel_token: Mutex<CancellationToken>,
    running: AtomicBool,
    request_context: Option<BrowserRequestContext>,
    browser_verification: Mutex<Option<ProbeResult>>,
    prefetched: Mutex<Option<grow::Primary>>,
    limiter: RateLimiter,
    performance: Mutex<Option<Arc<crate::performance::LivePolicy>>>,
    received_sha256: Mutex<Option<String>>,
    // Raw alternative URLs never enter DownloadRecord, UI events or logs.
    mirror_urls: Mutex<Vec<Url>>,
    qualified_mirrors: Mutex<Vec<mirrors::QualifiedMirror>>,
    tail_progress: tail::Progress,
    /// Where this transfer's parts live. None: the app data folder, where
    /// transfers started by older builds keep their parts.
    staging_dir: Mutex<Option<PathBuf>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredDownload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    torrent_priorities: Option<Arc<Vec<u8>>>,
    #[serde(flatten)]
    record: DownloadRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request_context: Option<BrowserRequestContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    browser_verification: Option<ProbeResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    mirror_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    staging_dir: Option<PathBuf>,
}

impl DownloadTask {
    fn new(
        record: DownloadRecord,
        request_context: Option<BrowserRequestContext>,
        analytics_sample: Option<crate::analytics::Sample>,
        quality_sample: Option<crate::quality::Sample>,
    ) -> Self {
        let remote_analytics = supports_remote_analytics(&record);
        Self {
            #[cfg(test)]
            checkpoint_test_delay: Duration::ZERO,
            #[cfg(feature = "test-tools")]
            trace: trace::Trace::enabled(),
            analytics_sample: Mutex::new(analytics_sample.filter(|_| remote_analytics)),
            quality_sample: Mutex::new(quality_sample.filter(|_| remote_analytics)),
            health: Arc::new(Default::default()),
            limiter: RateLimiter::new(record.speed_limit_bps),
            performance: Mutex::new(None),
            received_sha256: Mutex::new(None),
            mirror_urls: Mutex::new(Vec::new()),
            qualified_mirrors: Mutex::new(Vec::new()),
            tail_progress: tail::Progress::default(),
            staging_dir: Mutex::new(None),
            request_context,
            browser_verification: Mutex::new(None),
            prefetched: Mutex::new(None),
            paused: AtomicBool::new(record.status == DownloadStatus::Paused),
            power_resume: AtomicBool::new(false),
            record: RwLock::new(record),
            cancelled: AtomicBool::new(false),
            cancel_token: Mutex::new(CancellationToken::new()),
            running: AtomicBool::new(false),
        }
    }

    fn fresh_cancel_token(&self) -> CancellationToken {
        let mut guard = self
            .cancel_token
            .lock()
            .expect("cancel token mutex poisoned");
        let token = CancellationToken::new();
        *guard = token.clone();
        token
    }

    fn cancel(&self) {
        self.cancel_token
            .lock()
            .expect("cancel token mutex poisoned")
            .cancel();
    }

    fn check_stopped(&self, cancel: &CancellationToken) -> EngineResult<()> {
        if self.paused.load(Ordering::Acquire)
            || self.cancelled.load(Ordering::Acquire)
            || cancel.is_cancelled()
        {
            return Err(EngineError::Cancelled);
        }
        Ok(())
    }
}

pub struct DownloadManager {
    pub(crate) performance: Arc<crate::performance::Performance>,
    closing: AtomicBool,
    diagnostics: Arc<crate::diagnostics::Service>,
    analytics: Arc<crate::analytics::Analytics>,
    operation_health: crate::health::Operations,
    history_save_status: Mutex<crate::health_history::SaveStatus>,
    settings_update_lock: tokio::sync::Mutex<()>,
    completion_lock: tokio::sync::Mutex<()>,
    torrent_engine: TorrentEngine,
    torrent_imports: RwLock<HashMap<Uuid, PendingTorrentImport>>,
    torrent_checkpoint: Mutex<Instant>,
    torrent_configuration: tokio::sync::Mutex<serde_json::Value>,
    #[allow(clippy::type_complexity)] // This shared budget is updated under one lock.
    bandwidth_broker: Mutex<(Instant, u64, (bool, bool), (u64, u64))>,
    pending_torrent_sources: Mutex<Vec<BrowserTorrentOffer>>,
    app: AppHandle,
    client: Client,
    client_pools: Mutex<Vec<Client>>,
    tasks: RwLock<HashMap<Uuid, Arc<DownloadTask>>>,
    settings: RwLock<DownloadSettings>,
    queues: RwLock<Vec<QueueRecord>>,
    data_dir: PathBuf,
    parts_dir: PathBuf,
    // ponytail: serialize state writes and final renames; split locks if disk contention matters.
    persist_lock: tokio::sync::Mutex<()>,
    dirty_progress: Mutex<ProgressEvents>,
    minimize_to_tray: AtomicBool,
    limiter: RateLimiter,
    dispatch_lock: tokio::sync::Mutex<()>,
    /// Wakes the scheduler when a download is added or resumed, or a slot frees.
    dispatch_wake: tokio::sync::Notify,
    dispatch_suspended: AtomicBool,
    prompt_pins: prompt_pins::PromptPins,
    dismissed_browser_deliveries: Mutex<VecDeque<String>>,
    browser_streams: Mutex<HashMap<String, Arc<Mutex<std::io::BufWriter<std::fs::File>>>>>,
}

#[derive(Default)]
struct ProgressEvents {
    dirty: HashMap<Uuid, DownloadRecord>,
    status: HashMap<Uuid, DownloadStatus>,
}
impl ProgressEvents {
    fn structural(&mut self, record: &DownloadRecord) {
        self.dirty.remove(&record.id);
        self.status.insert(record.id, record.status.clone());
    }
    fn progress(&mut self, record: &DownloadRecord) {
        if self.status.get(&record.id) == Some(&record.status) {
            self.dirty.insert(record.id, record.clone().public_view());
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct BrowserTorrentOffer {
    id: String,
    source: String,
    state: String,
    options: serde_json::Value,
}

#[derive(Clone)]
struct PendingTorrentImport {
    source: String,
    metadata: Option<TorrentMetadata>,
    started: Instant,
    cancel: CancellationToken,
    error: Option<String>,
    native_loaded: bool,
}

fn plain_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return false;
            }
        }
        metadata.is_dir() && !metadata.file_type().is_symlink()
    })
}

async fn clean_import_stage(data_dir: &Path, id: Uuid) -> std::io::Result<()> {
    let root = data_dir.join("torrent-imports");
    let stage = root.join(id.to_string());
    if !plain_directory(&root) || !plain_directory(&stage) {
        return Ok(());
    }
    let marker = fs::read(stage.join("owner.json")).await?;
    if serde_json::from_slice::<Uuid>(&marker).ok() == Some(id) {
        fs::remove_dir_all(stage).await?;
    }
    Ok(())
}

async fn gc_torrent_orphans(data_dir: &Path, committed: &HashSet<Uuid>) -> std::io::Result<()> {
    let cache = data_dir.join("torrents");
    if plain_directory(&cache) {
        let mut entries = fs::read_dir(&cache).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((id, suffix)) = name.split_once('.') else {
                continue;
            };
            let Ok(id) = Uuid::parse_str(id) else {
                continue;
            };
            let owned = matches!(suffix, "torrent" | "resume")
                || ((suffix.starts_with("torrent.") || suffix.starts_with("resume."))
                    && suffix.ends_with(".tmp"));
            if owned && !committed.contains(&id) && entry.file_type().await?.is_file() {
                fs::remove_file(entry.path()).await?;
            }
        }
    }
    let imports = data_dir.join("torrent-imports");
    if plain_directory(&imports) {
        let mut entries = fs::read_dir(&imports).await?;
        while let Some(entry) = entries.next_entry().await? {
            if let Ok(id) = Uuid::parse_str(&entry.file_name().to_string_lossy()) {
                let _ = clean_import_stage(data_dir, id).await;
            }
        }
    }
    Ok(())
}

impl DownloadManager {
    pub async fn replace_source(
        &self,
        id: Uuid,
        source: String,
        reuse_verified_parts: bool,
    ) -> Result<DownloadRecord, String> {
        let url = Url::parse(source.trim()).map_err(|_| "Enter a valid download link.")?;
        if !matches!(
            url.scheme(),
            "http" | "https" | "ftp" | "ftps" | "ftpes" | "sftp"
        ) || url.host_str().is_none()
        {
            return Err("Use an HTTP, HTTPS, FTP, FTPS, FTPES or SFTP file link.".into());
        }
        if matches!(url.scheme(), "http" | "https")
            && (!url.username().is_empty() || url.password().is_some())
        {
            return Err("Use an HTTP or HTTPS link without embedded credentials.".into());
        }
        if remote_transport::is_remote_url(&url) {
            // Reject malformed remote sources before changing persisted URLs
            // or preserving previous parts in a separate recovery directory.
            remote_transport::validate_url(&url)?;
        }
        let _dispatch = self.dispatch_lock.lock().await;
        let task = self.task(id).await?;
        let mut record = task.record.read().await.clone();
        require_committed_handoff(&record)?;
        if record.torrent.is_some()
            || !matches!(
                record.status,
                DownloadStatus::Paused | DownloadStatus::Failed
            )
            || task.running.load(Ordering::Acquire)
        {
            return Err(
                "Pause this download and wait for it to stop before updating its link.".into(),
            );
        }
        let part_dir = self.part_dir(&task, id);
        if fs::try_exists(part_dir.join("publication.json"))
            .await
            .map_err(|e| e.to_string())?
        {
            return Err("This download has a pending publication. Resume it to reconcile the file before changing sources.".into());
        }
        if reuse_verified_parts && record.expected_sha256.is_none() {
            return Err("Reusing parts from another URL requires a trusted expected SHA-256. Add the download again with its published checksum, or replace the link without reusing partial data.".into());
        }
        // A same ETag on a new URL proves nothing. Only a trusted end-to-end
        // checksum can authorize cross-URL reuse; rebind individual checkpointed
        // ranges after the replacement source has been probed on the next run.
        let preserved = part_dir.with_file_name(format!(
            "{}.previous-source-{}",
            part_dir.file_name().unwrap_or_default().to_string_lossy(),
            Uuid::new_v4()
        ));
        let moved = if reuse_verified_parts {
            false
        } else {
            match fs::rename(&part_dir, &preserved).await {
                Ok(()) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(e.to_string()),
            }
        };
        record.url = url.into();
        record.status = DownloadStatus::Paused;
        record.error = None;
        if !reuse_verified_parts {
            record.downloaded_bytes = 0;
            record.segments.clear();
        }
        record.merged_bytes = 0;
        record.total_bytes = None;
        record.finished_at = None;
        record.resume_supported = None;
        record.extra.remove("retryAttempts");
        record.extra.remove("nextRetryAt");
        record.extra.remove("trustedSourceReusePending");
        record.extra.remove("mirrorStatus");
        record.extra.remove("mirrorCount");
        if reuse_verified_parts {
            record
                .extra
                .insert("trustedSourceReusePending".into(), json!(true));
        }
        self.tasks.write().await.insert(
            id,
            Arc::new(DownloadTask {
                health: task.health.clone(),
                staging_dir: Mutex::new(task.staging_dir.lock().unwrap().clone()),
                ..DownloadTask::new(record.clone(), None, self.analytics.prepare(), None)
            }),
        );
        if let Err(error) = self.persist_records().await {
            self.tasks.write().await.insert(id, task);
            if moved {
                let _ = fs::rename(&preserved, &part_dir).await;
            }
            return Err(error.to_string());
        }
        let had_coverage = task.health.observed_from_accept();
        if let Ok(replacement) = self.task(id).await {
            *replacement.quality_sample.lock().unwrap() =
                task.quality_sample.lock().unwrap().take();
        }
        self.register_analytics(&record).await;
        if let Ok(replacement) = self.task(id).await {
            if !had_coverage {
                replacement.health.clear();
            }
            replacement
                .health
                .cause(crate::health::Cause::SourceChanged);
        }
        self.emit_record(&record);
        self.dispatch_wake.notify_one();
        Ok(record)
    }

    pub async fn set_retry(&self, id: Uuid, enabled: bool) -> Result<DownloadRecord, String> {
        let _dispatch = self.dispatch_lock.lock().await;
        let task = self.task(id).await?;
        let snapshot = {
            let mut record = task.record.write().await;
            record.extra.insert("autoRetry".into(), json!(enabled));
            if !enabled
                && record.extra.remove("nextRetryAt").is_some()
                && record.status == DownloadStatus::Scheduled
            {
                record.status = DownloadStatus::Failed;
                record.scheduled_for = None;
            }
            record.clone()
        };
        self.persist_records().await.map_err(|e| e.to_string())?;
        self.emit_record(&snapshot);
        Ok(snapshot)
    }

    pub async fn load(app: AppHandle) -> Result<Arc<Self>, String> {
        let data_dir = crate::platform::app_data_dir()?;
        crate::platform::private_dir(&data_dir)
            .map_err(|error| format!("Could not protect app data directory: {error}"))?;
        let parts_dir = data_dir.join("parts");
        fs::create_dir_all(&parts_dir)
            .await
            .map_err(|error| format!("Could not create app data directory: {error}"))?;

        let default_download_dir = if let Some(root) = crate::platform::test_root()? {
            root.join("downloads")
        } else {
            app.path()
                .download_dir()
                .unwrap_or_else(|_| data_dir.join("downloads"))
        };
        fs::create_dir_all(&default_download_dir)
            .await
            .map_err(|error| format!("Could not create default download directory: {error}"))?;

        let settings_path = data_dir.join(SETTINGS_FILE);
        let mut settings = read_saved_json::<DownloadSettings>(&settings_path)
            .await
            .map_err(|e| e.to_string())?
            .unwrap_or_else(|| default_settings(&default_download_dir))
            .normalized();
        set_origin_request_limit(settings.max_requests_per_origin);
        apply_privacy_receipts(&mut settings, &data_dir);
        if !settings.local_crash_history {
            let _ = crate::health_history::clear(&data_dir);
        }

        let mut queues = read_saved_json::<Vec<QueueRecord>>(&data_dir.join(QUEUES_FILE))
            .await
            .map_err(|e| e.to_string())?
            .filter(|queues| !queues.is_empty())
            .unwrap_or_else(default_queues);
        if !queues
            .iter()
            .any(|queue| queue.name.eq_ignore_ascii_case("Default"))
        {
            queues.insert(
                0,
                QueueRecord {
                    name: default_queue_name(),
                    paused: false,
                    starts_at: None,
                    stops_at: None,
                    weekly_windows: vec![],
                },
            );
        }
        let selected_proxy = validated_http_proxy(&settings.network_proxy)?;
        *active_http_proxy()
            .write()
            .expect("HTTP proxy configuration poisoned") = selected_proxy;
        let client = download_client_builder()
            .build()
            .map_err(|error| format!("Could not initialize HTTP client: {error}"))?;

        let mut task_map = HashMap::new();
        let mut recovered_publications = Vec::new();
        let mut finished_stages = Vec::new();
        let state_path = data_dir.join(STATE_FILE);
        if let Some(records) = read_saved_json::<Vec<StoredDownload>>(&state_path)
            .await
            .map_err(|e| e.to_string())?
        {
            for stored in records {
                let mut record = stored.record;
                let part_dir = stored
                    .staging_dir
                    .clone()
                    .unwrap_or_else(|| parts_dir.join(record.id.to_string()));
                if let (Some(torrent), Some(priorities)) =
                    (&mut record.torrent, stored.torrent_priorities)
                {
                    torrent.priorities = priorities;
                }
                if record.status.is_active() {
                    record.status = DownloadStatus::Paused;
                    record.speed_bps = 0;
                    record.eta_seconds = None;
                    record.merged_bytes = 0;
                }
                // Linux deliberately does not persist browser request credentials or
                // the verified response body. A committed handoff interrupted before
                // publication must wait for browser reauthorization after restart.
                // Otherwise a queued transfer could run with missing credentials.
                if !cfg!(windows)
                    && record.torrent.is_none()
                    && stored.browser_verification.is_some()
                    && record
                        .extra
                        .get("handoffCommitted")
                        .and_then(|value| value.as_bool())
                        == Some(true)
                    && !matches!(
                        record.status,
                        DownloadStatus::Completed
                            | DownloadStatus::Failed
                            | DownloadStatus::Cancelled
                    )
                {
                    record.status = DownloadStatus::Paused;
                    record.scheduled_for = None;
                    record.speed_bps = 0;
                    record.eta_seconds = None;
                    record.extra.remove("handoffActivationPending");
                    record.extra.remove("handoffDisposition");
                    record.error = Some(
                        "Browser session ended on restart. Reauthorize this file in the browser before resuming."
                            .into(),
                    );
                }
                if record.status == DownloadStatus::Completed {
                    if record.torrent.is_none() && fs::symlink_metadata(&part_dir).await.is_ok() {
                        finished_stages.push((record.clone(), part_dir.clone()));
                    }
                } else if record.torrent.is_none() {
                    match recover_verified_publication(&part_dir, &mut record).await {
                        Ok(Some(file)) => recovered_publications.push((part_dir.clone(), file)),
                        Ok(None) => (),
                        Err(error) => {
                            record.status = DownloadStatus::Failed;
                            record.error = Some(error.to_string());
                        }
                    }
                }
                for segment in &mut record.segments {
                    segment.speed_bps = 0;
                    segment.active = false;
                }
                let id = record.id;
                if stored.browser_verification.is_some()
                    && record
                        .extra
                        .get("handoffCommitted")
                        .and_then(|v| v.as_bool())
                        != Some(true)
                {
                    record.extra.insert("handoffQualified".into(), json!(false));
                    record.error = Some("Verification stream was interrupted before ownership committed. Return this file to the browser.".into());
                }
                let has_trusted_hash = record.expected_sha256.is_some();
                let task = DownloadTask::new(record, stored.request_context, None, None);
                if has_trusted_hash {
                    *task.mirror_urls.lock().unwrap() = stored
                        .mirror_urls
                        .iter()
                        .filter_map(|item| crate::metalink::validate_mirror_url(item, true).ok())
                        .take(7)
                        .collect();
                }
                *task.browser_verification.lock().unwrap() = stored.browser_verification;
                *task.staging_dir.lock().unwrap() = stored.staging_dir;
                task_map.insert(id, Arc::new(task));
            }
        }

        let manager = Arc::new(Self {
            performance: crate::performance::Performance::load(&data_dir),
            closing: AtomicBool::new(false),
            diagnostics: Arc::new(crate::diagnostics::Service::new(
                app.clone(),
                data_dir.clone(),
            )),
            analytics: {
                let analytics = Arc::new(crate::analytics::Analytics::new(
                    &settings.analytics_consent,
                ));
                analytics.quality.configure(&settings.quality_consent);
                if analytics.quality.set_storage(data_dir.clone()).is_err() {
                    eprintln!("Quality delivery storage is unavailable; delivery is paused and downloads remain available.");
                }
                analytics
            },
            settings_update_lock: tokio::sync::Mutex::new(()),
            completion_lock: tokio::sync::Mutex::new(()),
            operation_health: Default::default(),
            history_save_status: Default::default(),
            torrent_engine: TorrentEngine::new(&data_dir.join("torrents"))?,
            torrent_imports: RwLock::new(HashMap::new()),
            torrent_checkpoint: Mutex::new(Instant::now()),
            torrent_configuration: tokio::sync::Mutex::new(serde_json::Value::Null),
            pending_torrent_sources: Mutex::new(
                read_saved_json::<Vec<BrowserTorrentOffer>>(&data_dir.join("torrent-offers.json"))
                    .await
                    .map_err(|e| e.to_string())?
                    .unwrap_or_default(),
            ),
            app,
            client_pools: Mutex::new(vec![client.clone()]),
            client,
            tasks: RwLock::new(task_map),
            minimize_to_tray: AtomicBool::new(settings.minimize_to_tray),
            limiter: RateLimiter::new(settings.speed_limit_bps),
            dispatch_lock: tokio::sync::Mutex::new(()),
            dispatch_wake: tokio::sync::Notify::new(),
            bandwidth_broker: Mutex::new((Instant::now(), 0, (false, false), (0, 0))),
            dispatch_suspended: AtomicBool::new(false),
            prompt_pins: Default::default(),
            dismissed_browser_deliveries: Mutex::new(VecDeque::new()),
            browser_streams: Mutex::default(),
            settings: RwLock::new(settings),
            queues: RwLock::new(queues),
            data_dir,
            parts_dir,
            persist_lock: tokio::sync::Mutex::new(()),
            dirty_progress: Mutex::new(ProgressEvents::default()),
        });
        manager
            .persist_settings()
            .await
            .map_err(|error| error.to_string())?;
        let startup_enabled = manager.settings.read().await.launch_on_start;
        if let Err(error) = sync_startup_registration(startup_enabled) {
            manager
                .settings
                .write()
                .await
                .extra
                .insert("runtimeWarning".into(), json!(error));
        }
        manager
            .persist_records()
            .await
            .map_err(|error| error.to_string())?;
        if !recovered_publications.is_empty() || !finished_stages.is_empty() {
            manager
                .acknowledge_catalog()
                .await
                .map_err(|e| e.to_string())?;
            for (part_dir, file) in recovered_publications {
                drop(file);
                let _ = fs::remove_dir_all(&part_dir).await;
                crate::staging::remove_leftovers(&part_dir).await;
            }
            for (record, part_dir) in finished_stages {
                remove_finished_stage(&record, &part_dir).await;
            }
        }
        manager
            .persist_queues()
            .await
            .map_err(|error| error.to_string())?;
        let committed = manager
            .list()
            .await
            .into_iter()
            .filter(|r| r.torrent.is_some())
            .map(|r| r.id)
            .collect::<HashSet<_>>();
        gc_torrent_orphans(&manager.data_dir, &committed)
            .await
            .map_err(|e| format!("Cannot clean owned import cache: {e}"))?;
        for record in manager.list().await {
            if let Some(torrent) = &record.torrent {
                let result = manager.torrent_engine.call(json!({"op":"add", "id":record.id,
                    "source":torrent.metadata_path, "restore":true, "destination":record.destination,
                    "priorities":torrent.priorities, "config":manager.settings.read().await.torrent})).await;
                if result.is_ok() {
                    manager.torrent_engine.call(json!({"op":"limit", "id":record.id, "downloadLimit":record.speed_limit_bps.min(i32::MAX as u64)})).await?;
                    manager.torrent_engine.call(json!({"op":"sequential", "id":record.id, "enabled":torrent.sequential})).await?;
                    if manager.torrent_engine.recovered_unclean {
                        manager
                            .torrent_engine
                            .call(json!({"op":"recheck", "id":record.id}))
                            .await?;
                        manager.task(record.id).await?.record.write().await.error = Some("Recovered after an unclean shutdown; verifying payload before transfer.".into());
                    }
                }
                if let Err(error) = result {
                    let task = manager.task(record.id).await?;
                    let mut record = task.record.write().await;
                    record.status = DownloadStatus::Failed;
                    record.error = Some(error);
                }
            }
        }
        for record in manager.list().await {
            if record
                .extra
                .get("handoffActivationPending")
                .and_then(|v| v.as_bool())
                == Some(true)
            {
                let _ = manager.activate_handoff_record(record.id).await;
            }
        }
        for record in manager.list().await {
            if record.torrent.is_some() {
                let _ = manager.acknowledge_torrent_offer(&record.url, "imported");
            }
        }
        manager.start_scheduler();
        tauri::async_runtime::spawn(manager.analytics.clone().run());
        Ok(manager)
    }

    fn reject_diagnostics(&self) -> Result<(), String> {
        if self.closing.load(Ordering::Acquire) {
            return Err("Fetchrail is shutting down.".into());
        }
        if self.diagnostics.active() {
            Err("Diagnostics is running. Cancel it or wait before starting transfers.".into())
        } else {
            Ok(())
        }
    }
    pub fn diagnostics(&self) -> &Arc<crate::diagnostics::Service> {
        &self.diagnostics
    }
    fn reject_active_update(&self) -> Result<(), String> {
        #[cfg(windows)]
        if self
            .app
            .try_state::<crate::install::Updates>()
            .is_some_and(|u| {
                matches!(
                    u.status(),
                    crate::install::UpdateStatus::Checking
                        | crate::install::UpdateStatus::Downloading { .. }
                )
            })
        {
            return Err(
                "Wait for the application update to finish before running performance tests."
                    .into(),
            );
        }
        #[cfg(target_os = "linux")]
        if self
            .app
            .try_state::<crate::linux_updates::Updates>()
            .is_some_and(|u| {
                matches!(
                    u.status(),
                    crate::linux_updates::Status::Checking
                        | crate::linux_updates::Status::Downloading { .. }
                )
            })
        {
            return Err(
                "Wait for the application update to finish before running performance tests."
                    .into(),
            );
        }
        Ok(())
    }

    pub async fn start_diagnostics(&self, network: bool) -> Result<String, String> {
        let _dispatch = self.dispatch_lock.lock().await;
        if self.performance.running() {
            return Err("Cancel the performance calibration before running Diagnostics.".into());
        }
        self.reject_diagnostics()?;
        self.reject_active_update()?;
        if !self.torrent_imports.read().await.is_empty() {
            return Err("Finish or cancel the open torrent import before diagnostics.".into());
        }
        for task in self.tasks.read().await.values() {
            let record = task.record.read().await;
            if task.running.load(Ordering::Acquire)
                || record.status.is_active()
                || matches!(
                    record.status,
                    DownloadStatus::Queued | DownloadStatus::Scheduled
                )
            {
                return Err("Pause active, queued and scheduled transfers, including seeders, before diagnostics. Transfers are never paused automatically.".into());
            }
        }
        self.diagnostics
            .start(self.settings.read().await.clone(), network)
    }

    pub async fn add(
        self: &Arc<Self>,
        request: AddDownloadRequest,
    ) -> Result<DownloadRecord, String> {
        self.reject_diagnostics()?;
        let _dispatch = self.dispatch_lock.lock().await;
        self.reject_diagnostics()?;
        self.add_inner(request, true).await
    }

    pub async fn get_handoff(&self, key: &str) -> Vec<DownloadRecord> {
        let _dispatch = self.dispatch_lock.lock().await;
        let prefix = format!("{key}:");
        self.list()
            .await
            .into_iter()
            .filter(|r| {
                r.extra
                    .get("handoffId")
                    .and_then(|v| v.as_str())
                    .is_some_and(|id| id.starts_with(&prefix))
            })
            .collect()
    }

    pub async fn commit_handoff(
        self: &Arc<Self>,
        key: &str,
        auto_start: bool,
        confirm: bool,
    ) -> Result<Vec<DownloadRecord>, String> {
        let operation = self
            .operation_health
            .start(crate::health::Context::BrowserCommit);
        let result = {
            let span = operation.health.guard(crate::health::Phase::Probe);
            let result = self
                .commit_handoff_observed(key, auto_start, confirm, &operation.health)
                .await;
            span.observe(&result);
            result
        };
        self.operation_health.finish(operation, result.is_err());
        result
    }
    async fn commit_handoff_observed(
        self: &Arc<Self>,
        key: &str,
        auto_start: bool,
        confirm: bool,
        health: &crate::health::Health,
    ) -> Result<Vec<DownloadRecord>, String> {
        self.reject_diagnostics()?;
        let dispatch = self.dispatch_lock.lock().await;
        self.reject_diagnostics()?;
        let prefix = format!("{key}:");
        let mut records = self
            .list()
            .await
            .into_iter()
            .filter(|r| {
                r.extra
                    .get("handoffId")
                    .and_then(|v| v.as_str())
                    .is_some_and(|id| id.starts_with(&prefix))
            })
            .collect::<Vec<_>>();
        if records.is_empty() {
            return Err("Handoff has not been accepted yet.".into());
        }
        if records
            .iter()
            .any(|r| r.status == DownloadStatus::Cancelled)
        {
            return Err("Handoff was rolled back.".into());
        }
        if records
            .iter()
            .any(|r| r.extra.get("handoffQualified").and_then(|v| v.as_bool()) != Some(true))
        {
            return Err(
                "Handoff validation was interrupted. Return this file to the browser.".into(),
            );
        }
        let previous = records
            .iter()
            .map(|r| (r.id, r.clone()))
            .collect::<Vec<_>>();
        // Background saves must not publish provisional handoff flags.
        let persist = self.persist_lock.lock().await;
        for record in &mut records {
            let task = self.task(record.id).await?;
            let mut saved = task.record.write().await;
            if saved
                .extra
                .get("handoffCommitted")
                .and_then(|v| v.as_bool())
                != Some(true)
            {
                saved.extra.insert(
                    "handoffDisposition".into(),
                    json!(if auto_start {
                        "activate"
                    } else if confirm {
                        "confirm"
                    } else {
                        "paused"
                    }),
                );
                saved
                    .extra
                    .insert("handoffActivationPending".into(), json!(auto_start));
                if confirm {
                    saved.error = Some(
                        "Browser handoff accepted. Review the file and choose Resume to start."
                            .into(),
                    );
                } else {
                    saved.error = None;
                }
            }
            saved.extra.insert("handoffCommitted".into(), json!(true));
            *record = saved.clone();
        }
        let result = {
            let span = health.guard(crate::health::Phase::Catalog);
            let result = self.persist_records_locked().await;
            span.observe(&result);
            result
        };
        if let Err(error) = result {
            health.cause(crate::health::Cause::Catalog);
            for (id, value) in previous {
                let task = self.task(id).await?;
                let mut saved = task.record.write().await;
                *saved = value;
            }
            return Err(error.to_string());
        }
        drop(persist);
        drop(dispatch);
        for record in &records {
            let _ = self.activate_handoff_record(record.id).await;
        }
        Ok(records)
    }

    async fn activate_handoff_record(self: &Arc<Self>, id: Uuid) -> Result<(), String> {
        #[cfg(feature = "test-tools")]
        if crate::platform::test_root()?
            .is_some_and(|root| root.join("hold-browser-activation").exists())
        {
            return Err("Injected interruption before handoff activation.".into());
        }
        let _dispatch = self.dispatch_lock.lock().await;
        let task = self.task(id).await?;
        let previous = task.record.read().await.clone();
        if previous
            .extra
            .get("handoffActivationPending")
            .and_then(|v| v.as_bool())
            != Some(true)
        {
            return Ok(());
        }
        require_committed_handoff(&previous)?;
        let _persist = self.persist_lock.lock().await;
        {
            let mut record = task.record.write().await;
            record.status = if record.scheduled_for.is_some_and(|when| when > Utc::now()) {
                DownloadStatus::Scheduled
            } else {
                record.scheduled_for = None;
                DownloadStatus::Queued
            };
            record.extra.remove("handoffActivationPending");
            record.extra.remove("handoffDisposition");
            record.error = None;
        }
        if let Err(error) = self.persist_records_locked().await {
            let mut record = task.record.write().await;
            *record = previous;
            record.error = Some(format!(
                "Browser handoff accepted; activation needs retry: {error}"
            ));
            return Err(error.to_string());
        }
        task.paused.store(false, Ordering::Release);
        task.cancelled.store(false, Ordering::Release);
        self.emit_record(&*task.record.read().await);
        self.dispatch_wake.notify_one();
        Ok(())
    }

    pub(crate) async fn retry_browser_activations(self: &Arc<Self>) {
        for record in self.list().await {
            if browser_delivery::is_browser_delivery(&record) {
                continue;
            }
            if record
                .extra
                .get("handoffActivationPending")
                .and_then(|v| v.as_bool())
                == Some(true)
            {
                let _ = self.activate_handoff_record(record.id).await;
            }
        }
    }

    pub async fn import_torrent(
        self: &Arc<Self>,
        request: TorrentImportRequest,
    ) -> Result<serde_json::Value, String> {
        // Reserve a cancellable metadata import while holding shared admission.
        // Never retain the dispatch lock during an untrusted remote metadata fetch.
        let dispatch = self.dispatch_lock.lock().await;
        self.reject_diagnostics()?;
        let mut imports = self.torrent_imports.write().await;
        if self.dispatch_suspended.load(Ordering::Acquire) {
            return Err("App is shutting down.".into());
        }
        if imports.len() >= 4 {
            return Err("Finish or cancel an open torrent import first.".into());
        }
        let id = Uuid::new_v4();
        let source = request.source.trim().to_owned();
        let options = self
            .pending_torrent_sources
            .lock()
            .map_err(|e| e.to_string())?
            .iter()
            .find(|o| o.source == source && o.state == "offered")
            .map(|o| o.options.clone())
            .unwrap_or(json!({}));
        let cancel = CancellationToken::new();
        imports.insert(
            id,
            PendingTorrentImport {
                source: source.clone(),
                metadata: None,
                started: Instant::now(),
                cancel: cancel.clone(),
                error: None,
                native_loaded: false,
            },
        );
        drop(imports);
        drop(dispatch);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        let manager = self.clone();
        let operation = self
            .operation_health
            .start(crate::health::Context::TorrentImport);
        tauri::async_runtime::spawn(async move {
            let result = {
                let span = operation.health.guard(crate::health::Phase::Probe);
                let result = tokio::select! {
                    result = tokio::time::timeout_at(deadline, manager.resolve_torrent_import(id, &source, &operation.health)) => result.unwrap_or_else(|_| {
                        operation.health.failure(crate::health::Phase::Probe);
                        operation.health.cause(crate::health::Cause::Timeout);
                        Err("Torrent metadata timed out after two minutes. Cancel and retry.".into())
                    }),
                    _ = cancel.cancelled() => {
                        operation.health.failure(crate::health::Phase::Probe);
                        operation.health.cause(crate::health::Cause::Cancelled);
                        Err("Torrent import cancelled.".into())
                    },
                };
                span.observe(&result);
                result
            };
            let failed = result.is_err();
            manager.operation_health.finish(operation, failed);
            if let Some(import) = manager.torrent_imports.write().await.get_mut(&id) {
                match result {
                    Ok(metadata) => {
                        if metadata.is_some() {
                            import.metadata = metadata;
                        }
                        import.native_loaded = source.starts_with("magnet:");
                    }
                    Err(error) => import.error = Some(error),
                }
            }
            if failed || cancel.is_cancelled() {
                let _ = manager
                    .torrent_engine
                    .call(json!({"op":"remove", "id":id}))
                    .await;
                let _ = fs::remove_file(
                    manager
                        .data_dir
                        .join("torrents")
                        .join(format!("{id}.torrent")),
                )
                .await;
            }
        });
        // Return the reserved ID before networking, so cancellation exists from the first byte.
        Ok(json!({"id":id, "metadata":null, "options":options}))
    }

    async fn resolve_torrent_import(
        &self,
        id: Uuid,
        source: &str,
        health: &crate::health::Health,
    ) -> Result<Option<TorrentMetadata>, String> {
        let path = self.data_dir.join("torrents").join(format!("{id}.torrent"));
        let metadata = if source.starts_with("magnet:") {
            let staging = self.data_dir.join("torrent-imports").join(id.to_string());
            crate::platform::private_dir(&self.data_dir.join("torrent-imports"))
                .map_err(|e| e.to_string())?;
            crate::platform::private_dir(&staging).map_err(|e| e.to_string())?;
            write_json_atomic(&staging.join("owner.json"), &id)
                .await
                .map_err(|e| e.to_string())?;
            self.torrent_engine.call(json!({"op":"add", "id":id, "source":source,
                "destination":staging, "importing":true, "config":self.settings.read().await.torrent})).await?;
            if let Some(import) = self.torrent_imports.write().await.get_mut(&id) {
                import.native_loaded = true;
            }
            loop {
                let import = self
                    .torrent_imports
                    .read()
                    .await
                    .get(&id)
                    .cloned()
                    .ok_or("Torrent import was cancelled.")?;
                if let Some(metadata) = import.metadata {
                    break Some(metadata);
                }
                if let Some(error) = import.error {
                    return Err(error);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        } else {
            let bytes = if source.starts_with("http://") || source.starts_with("https://") {
                let (response, _origin, _global) = send_admitted(
                    &self.client,
                    self.client.get(source),
                    &CancellationToken::new(),
                    Some(health),
                    #[cfg(feature = "test-tools")]
                    None,
                )
                .await
                .map_err(|e| {
                    health.cause(e.health_cause(None));
                    e.to_string()
                })?;
                if !response.status().is_success() {
                    health.failure(crate::health::Phase::Headers);
                    health.cause(EngineError::Http(response.status()).health_cause(None));
                }
                let response = response
                    .error_for_status()
                    .map_err(|e| e.without_url().to_string())?;
                if response
                    .content_length()
                    .is_some_and(|size| size > 32 * 1024 * 1024)
                {
                    return Err("Torrent metadata exceeds 32 MiB.".into());
                }
                let mut bytes = Vec::new();
                let mut stream = response.bytes_stream();
                loop {
                    let next = {
                        let _span = health.guard(crate::health::Phase::Body);
                        stream.next().await
                    };
                    let Some(chunk) = next else {
                        break;
                    };
                    let chunk = chunk.map_err(|e| {
                        health.failure(crate::health::Phase::Body);
                        let error = EngineError::Request(e.without_url());
                        health.cause(error.health_cause(None));
                        error.to_string()
                    })?;
                    health
                        .received
                        .fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    if bytes.len() + chunk.len() > 32 * 1024 * 1024 {
                        return Err("Torrent metadata exceeds 32 MiB.".into());
                    }
                    bytes.extend_from_slice(&chunk);
                }
                bytes
            } else {
                let info = fs::metadata(source).await.map_err(|e| e.to_string())?;
                if info.len() > 32 * 1024 * 1024 {
                    return Err("Torrent metadata exceeds 32 MiB.".into());
                }
                fs::read(source).await.map_err(|e| e.to_string())?
            };
            {
                let span = health.guard(crate::health::Phase::Write);
                let result = fs::write(&path, bytes).await;
                span.observe(&result);
                result.map_err(|e| {
                    health.cause(crate::health::Cause::Disk);
                    e.to_string()
                })?;
            }
            let inspected = {
                let span = health.guard(crate::health::Phase::Verify);
                let result = self
                    .torrent_engine
                    .call(json!({"op":"inspect", "path":path}))
                    .await;
                span.observe(&result);
                result
            };
            let value = match inspected {
                Ok(value) => value,
                Err(error) => {
                    health.failure(crate::health::Phase::Verify);
                    health.cause(crate::health::Cause::Unknown);
                    let _ = fs::remove_file(&path).await;
                    return Err(error);
                }
            };
            let metadata: TorrentMetadata =
                serde_json::from_value(value).map_err(|e| e.to_string())?;
            if let Err(error) = self.check_torrent_duplicate(&metadata.hashes).await {
                let _ = fs::remove_file(&path).await;
                return Err(error);
            }
            Some(metadata)
        };
        Ok(metadata)
    }

    fn persist_torrent_offers(&self, offers: &[BrowserTorrentOffer]) -> Result<(), String> {
        let bytes = serde_json::to_vec(offers).map_err(|e| e.to_string())?;
        crate::platform::write_private_atomic(&self.data_dir.join("torrent-offers.json"), &bytes)
            .map_err(|e| e.to_string())
    }
    pub fn offer_torrent_sources(
        &self,
        sources: Vec<String>,
        frontend_ready: bool,
    ) -> Result<(), String> {
        let mut pending = self
            .pending_torrent_sources
            .lock()
            .map_err(|e| e.to_string())?;
        if sources.len()
            + pending
                .iter()
                .filter(|o| matches!(o.state.as_str(), "staged" | "offered"))
                .count()
            > 100
        {
            return Err("Finish pending torrent offers before adding more.".into());
        }
        let old = pending.clone();
        if pending.len() > 400 {
            pending.retain(|o| matches!(o.state.as_str(), "staged" | "offered"));
        }
        for source in sources {
            if !pending
                .iter()
                .any(|o| o.source == source && o.state == "offered")
            {
                pending.push(BrowserTorrentOffer {
                    id: Uuid::new_v4().to_string(),
                    source,
                    state: "offered".into(),
                    options: json!({}),
                });
            }
        }
        if let Err(error) = self.persist_torrent_offers(&pending) {
            *pending = old;
            return Err(error);
        }
        if frontend_ready {
            let sources = pending
                .iter()
                .filter(|o| o.state == "offered")
                .map(|o| &o.source)
                .collect::<Vec<_>>();
            if !sources.is_empty() {
                self.app
                    .emit("fetchrail://torrent-sources", sources)
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }
    pub(crate) fn torrent_offer_receipt(&self, id: &str) -> Option<serde_json::Value> {
        let offers = self.pending_torrent_sources.lock().ok()?;
        let offer = offers.iter().find(|o| o.id == id)?;
        let committed = matches!(offer.state.as_str(), "offered" | "imported" | "declined");
        Some(
            json!({"state":if committed { "committed" } else if offer.state == "aborted" { "aborted" } else { "staged" }, "ids":[id], "committed":committed, "statuses":[offer.state]}),
        )
    }
    pub(crate) fn transition_torrent_offer(
        &self,
        id: &str,
        commit: bool,
    ) -> Result<serde_json::Value, String> {
        let mut offers = self
            .pending_torrent_sources
            .lock()
            .map_err(|e| e.to_string())?;
        let old = offers.clone();
        let offer = offers
            .iter_mut()
            .find(|o| o.id == id)
            .ok_or("Torrent offer not found.")?;
        if offer.state == "staged" {
            offer.state = if commit { "offered" } else { "aborted" }.into();
        }
        if let Err(error) = self.persist_torrent_offers(&offers) {
            *offers = old;
            return Err(error);
        }
        drop(offers);
        if !commit {
            self.discard_browser_torrent(id);
        }
        if commit {
            let _ = self.offer_torrent_sources(Vec::new(), true);
        }
        Ok(self.torrent_offer_receipt(id).unwrap())
    }
    pub(crate) fn discard_browser_torrent(&self, id: &str) {
        if Uuid::parse_str(id).is_ok() {
            let _ = std::fs::remove_file(
                self.data_dir
                    .join("browser-offers")
                    .join(format!("{id}.torrent")),
            );
        }
    }
    fn acknowledge_torrent_offer(&self, source: &str, state: &str) -> Result<(), String> {
        let mut offers = self
            .pending_torrent_sources
            .lock()
            .map_err(|e| e.to_string())?;
        let old = offers.clone();
        for offer in offers
            .iter_mut()
            .filter(|o| o.source == source && o.state == "offered")
        {
            offer.state = state.into();
        }
        if let Err(error) = self.persist_torrent_offers(&offers) {
            *offers = old;
            return Err(error);
        }
        if offers.iter().any(|o| {
            o.source == source
                && o.state == state
                && Path::new(source).parent()
                    == Some(self.data_dir.join("browser-offers").as_path())
                && Path::new(source).file_stem().and_then(|s| s.to_str()) == Some(o.id.as_str())
        }) {
            let _ = std::fs::remove_file(source);
        }
        Ok(())
    }
    pub(crate) async fn prepare_browser_torrent(
        &self,
        id: &str,
        url: &str,
        context: Option<&BrowserRequestContext>,
        expected_sha256: Option<&str>,
    ) -> Result<String, String> {
        if self
            .pending_torrent_sources
            .lock()
            .map_err(|e| e.to_string())?
            .iter()
            .filter(|o| matches!(o.state.as_str(), "staged" | "offered"))
            .count()
            >= 100
        {
            return Err("Finish pending torrent confirmations before adding more.".into());
        }
        if url.starts_with("magnet:") {
            if expected_sha256.is_some() {
                return Err("A magnet has no HTTP descriptor to verify with SHA-256.".into());
            }
            return Ok(url.to_owned());
        }
        let root = self.data_dir.join("browser-offers");
        crate::platform::private_dir(&root).map_err(|e| e.to_string())?;
        let path = root.join(format!("{id}.torrent"));
        let cancel = CancellationToken::new();
        let (mut response, _origin, _global) = tokio::time::timeout(
            Duration::from_secs(20),
            send_admitted(
                &self.client,
                self.client
                    .get(url)
                    .headers(context_headers(context).map_err(|e| e.to_string())?),
                &cancel,
                None,
                #[cfg(feature = "test-tools")]
                None,
            ),
        )
        .await
        .map_err(|_| "Torrent descriptor timed out.")?
        .map_err(|e| e.to_string())?;
        if !response.status().is_success() {
            return Err(
                "Torrent descriptor could not be fetched. Save it in the browser instead.".into(),
            );
        }
        let mut bytes = Vec::new();
        tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| e.without_url().to_string())?
            {
                if bytes.len() + chunk.len() > 32 * 1024 * 1024 {
                    return Err("Torrent metadata exceeds 32 MiB.".to_string());
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(())
        })
        .await
        .map_err(|_| "Torrent descriptor timed out.")??;
        if let Some(expected) = normalize_sha256(expected_sha256)? {
            if format!("{:x}", Sha256::digest(&bytes)) != expected {
                return Err(
                    "Torrent descriptor SHA-256 did not match. Finish it in the browser.".into(),
                );
            }
        }
        crate::platform::write_private_atomic(&path, &bytes).map_err(|e| e.to_string())?;
        self.torrent_engine
            .call(json!({"op":"inspect", "path":path}))
            .await?;
        Ok(path.to_string_lossy().into_owned())
    }
    pub(crate) fn stage_browser_torrent(
        &self,
        id: &str,
        source: String,
        options: serde_json::Value,
    ) -> Result<(), String> {
        let mut offers = self
            .pending_torrent_sources
            .lock()
            .map_err(|e| e.to_string())?;
        if offers.iter().any(|o| o.id == id) {
            return Ok(());
        }
        if offers
            .iter()
            .filter(|o| matches!(o.state.as_str(), "staged" | "offered"))
            .count()
            >= 100
        {
            return Err("Finish pending torrent offers before adding more.".into());
        }
        let old = offers.clone();
        if offers.len() > 400 {
            offers.retain(|o| matches!(o.state.as_str(), "staged" | "offered"));
        }
        offers.push(BrowserTorrentOffer {
            id: id.into(),
            source,
            options,
            state: "staged".into(),
        });
        if let Err(error) = self.persist_torrent_offers(&offers) {
            *offers = old;
            return Err(error);
        }
        Ok(())
    }

    async fn check_torrent_duplicate(&self, hashes: &[String]) -> Result<(), String> {
        if self
            .list()
            .await
            .iter()
            .filter_map(|r| r.torrent.as_ref())
            .any(|t| t.hashes.iter().any(|hash| hashes.contains(hash)))
        {
            return Err("This torrent is already in Fetchrail.".into());
        }
        Ok(())
    }

    pub async fn torrent_import_status(&self, id: Uuid) -> Result<serde_json::Value, String> {
        let import = self
            .torrent_imports
            .read()
            .await
            .get(&id)
            .cloned()
            .ok_or("Torrent import expired or was cancelled.")?;
        if let Some(error) = import.error {
            return Err(error);
        }
        if import.metadata.is_none() && import.native_loaded {
            self.torrent_engine
                .call(json!({"op":"details", "id":id}))
                .await?;
        }
        Ok(json!({"id":id, "metadata":import.metadata}))
    }

    pub async fn cancel_torrent_import(&self, id: Uuid) -> Result<(), String> {
        // Commit and cancellation share the ownership transition, never the network read.
        let _dispatch = self.dispatch_lock.lock().await;
        let Some(entry) = self.torrent_imports.write().await.remove(&id) else {
            return Ok(());
        };
        entry.cancel.cancel();
        self.acknowledge_torrent_offer(&entry.source, "declined")?;
        if entry.source.starts_with("magnet:") {
            self.torrent_engine
                .call(json!({"op":"remove", "id":id}))
                .await?;
        }
        let _ = fs::remove_file(self.data_dir.join("torrents").join(format!("{id}.torrent"))).await;
        let _ = fs::remove_file(self.data_dir.join("torrents").join(format!("{id}.resume"))).await;
        let _ = clean_import_stage(&self.data_dir, id).await;
        // The engine never downloads payload in the private staging directory.
        Ok(())
    }

    pub async fn commit_torrent(
        &self,
        request: TorrentCommitRequest,
    ) -> Result<DownloadRecord, String> {
        let _dispatch = self.dispatch_lock.lock().await;
        self.reject_diagnostics()?;
        let import = self
            .torrent_imports
            .read()
            .await
            .get(&request.id)
            .cloned()
            .ok_or("Torrent import is not available.")?;
        let source = import.source;
        let offered_source = source.clone();
        let browser_options = self
            .pending_torrent_sources
            .lock()
            .map_err(|e| e.to_string())?
            .iter()
            .find(|o| o.source == source)
            .map(|o| o.options.clone())
            .unwrap_or(json!({}));
        if let Some(error) = import.error {
            return Err(error);
        }
        let metadata = import
            .metadata
            .ok_or("Wait for torrent metadata before starting.")?;
        self.check_torrent_duplicate(&metadata.hashes).await?;
        if request.priorities.len() != metadata.file_count
            || request.priorities.iter().any(|p| ![0, 1, 4, 7].contains(p))
        {
            return Err("Invalid torrent file priorities.".into());
        }
        let wanted = metadata
            .files
            .iter()
            .filter(|f| request.priorities[f.index] > 0)
            .map(|f| f.size)
            .sum::<u64>();
        if wanted == 0 {
            return Err("Select at least one nonempty file.".into());
        }
        let queue = self
            .canonical_queue_name(&request.queue)
            .await
            .ok_or("Queue not found.")?;
        let directory = PathBuf::from(request.directory.trim());
        if !directory.is_absolute() {
            return Err("Choose a full destination folder path.".into());
        }
        self.validate_torrent_storage(&directory, &metadata, request.verify_existing)
            .await?;
        fs::create_dir_all(&directory)
            .await
            .map_err(|e| e.to_string())?;
        let directory = fs::canonicalize(directory)
            .await
            .map_err(|e| e.to_string())?;
        self.validate_torrent_storage(&directory, &metadata, request.verify_existing)
            .await?;
        let id = request.id;
        let path = self.data_dir.join("torrents").join(format!("{id}.torrent"));
        if source.starts_with("magnet:") {
            self.torrent_engine
                .call(json!({"op":"remove", "id":id}))
                .await?;
            let _ = clean_import_stage(&self.data_dir, id).await;
        }
        let settings = self.settings.read().await.clone();
        let mut record = DownloadRecord {
            id,
            extra: Default::default(),
            expected_sha256: None,
            url: source,
            file_name: metadata.name,
            destination: directory.to_string_lossy().into_owned(),
            status: if request.start_paused {
                DownloadStatus::Paused
            } else if request.scheduled_for.is_some_and(|t| t > Utc::now()) {
                DownloadStatus::Scheduled
            } else {
                DownloadStatus::Queued
            },
            total_bytes: Some(wanted),
            downloaded_bytes: 0,
            merged_bytes: 0,
            speed_bps: 0,
            eta_seconds: None,
            connections: 0,
            requested_connections: None,
            connections_manual: true,
            error: None,
            created_at: Utc::now(),
            finished_at: None,
            queue,
            scheduled_for: request.scheduled_for,
            segments: Vec::new(),
            name_locked: true,
            speed_limit_bps: browser_options["speedLimitBps"].as_u64().unwrap_or(0),
            resume_supported: Some(true),
            completion_options: Default::default(),
            progress_requested: false,
            torrent: Some(TorrentSummary {
                hashes: metadata.hashes,
                ratio_limit: settings.torrent.ratio_limit,
                seed_time_limit: settings.torrent.seed_time_limit,
                priorities: Arc::new(request.priorities),
                metadata_path: path.to_string_lossy().into_owned(),
                ..Default::default()
            }),
        };
        self.tasks.write().await.insert(
            id,
            Arc::new(DownloadTask::new(
                record.clone(),
                None,
                self.analytics.prepare(),
                self.analytics.quality.prepare(),
            )),
        );
        if let Err(error) = self.persist_records().await {
            self.tasks.write().await.remove(&id);
            return Err(error.to_string());
        }
        // Commit the visible row before a native mutation, so a timeout cannot create a ghost.
        if let Err(error) = self.torrent_engine.call(json!({"op":"add", "id":id, "source":path,
            "destination":directory, "priorities":record.torrent.as_ref().unwrap().priorities, "config":settings.torrent})).await {
            record.status = DownloadStatus::Failed;
            record.error = Some(format!("Torrent was saved but startup needs recovery: {error}"));
            *self.task(id).await?.record.write().await = record.clone();
            let _ = self.persist_records().await;
        }
        self.register_analytics(&record).await;
        self.torrent_imports.write().await.remove(&id);
        self.dispatch_wake.notify_one();
        let _ = self.acknowledge_torrent_offer(&offered_source, "imported");
        // The durable row is committed. Configuration failure must not turn success into a ghost job.
        if let Err(error) = self.apply_torrent_budget().await {
            let task = self.task(id).await?;
            let mut saved = task.record.write().await;
            saved.error = Some(format!(
                "Added successfully; network configuration needs retry: {error}"
            ));
            record = saved.clone();
            drop(saved);
            let _ = self.persist_records().await;
        }
        self.emit_record(&record);
        Ok(record)
    }

    pub async fn torrent_command(
        &self,
        id: Uuid,
        mut request: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        self.reject_diagnostics()?;
        // Details do not take the scheduler lock; mutating storage/selection does.
        let _dispatch = if request["op"] != "details" {
            Some(self.dispatch_lock.lock().await)
        } else {
            None
        };
        self.reject_diagnostics()?;
        let task = self.task(id).await?;
        if task.record.read().await.torrent.is_none() {
            return Err("This transfer is not a torrent.".into());
        }
        let op = request["op"]
            .as_str()
            .ok_or("Missing torrent command.")?
            .to_owned();
        request["id"] = json!(id);
        if op == "goals" {
            let ratio = request["ratioLimit"]
                .as_f64()
                .ok_or("Invalid ratio limit.")?;
            if !ratio.is_finite() || ratio < 0.0 {
                return Err("Ratio must be zero (unlimited) or positive.".into());
            }
            let time = request["seedTimeLimit"]
                .as_u64()
                .ok_or("Invalid sharing time.")?;
            let mut record = task.record.write().await;
            let t = record.torrent.as_mut().unwrap();
            t.ratio_limit = ratio;
            t.seed_time_limit = time;
            drop(record);
            self.persist_records().await.map_err(|e| e.to_string())?;
            self.emit_record(&*task.record.read().await);
            return Ok(json!({}));
        }
        if ![
            "details",
            "recheck",
            "priorities",
            "sequential",
            "move",
            "announce",
            "tracker",
            "removeTracker",
            "peer",
        ]
        .contains(&op.as_str())
        {
            return Err("Unsupported torrent action.".into());
        }
        if op == "priorities" {
            let priorities: Vec<u8> =
                serde_json::from_value(request["priorities"].clone()).map_err(|e| e.to_string())?;
            let record = task.record.read().await;
            if priorities.len() != record.torrent.as_ref().unwrap().priorities.len()
                || priorities.iter().any(|p| ![0, 1, 4, 7].contains(p))
                || !priorities.iter().any(|p| *p > 0)
            {
                return Err("Select valid priorities and at least one wanted file.".into());
            }
        }
        if op == "move" {
            if task.running.load(Ordering::Acquire) {
                return Err("Pause the torrent before moving its files.".into());
            }
            let directory = PathBuf::from(request["path"].as_str().ok_or("Missing folder.")?);
            if !directory.is_absolute() {
                return Err("Choose a full destination folder path.".into());
            }
            let details = self
                .torrent_engine
                .call(json!({"op":"details", "id":id}))
                .await?;
            let metadata: TorrentMetadata =
                serde_json::from_value(details["metadata"].clone()).map_err(|e| e.to_string())?;
            self.validate_torrent_storage(&directory, &metadata, false)
                .await?;
            fs::create_dir_all(&directory)
                .await
                .map_err(|e| e.to_string())?;
        }
        let value = self.torrent_engine.call(request.clone()).await?;
        if op == "sequential" || op == "priorities" {
            let mut record = task.record.write().await;
            let t = record.torrent.as_mut().unwrap();
            if op == "sequential" {
                t.sequential = request["enabled"].as_bool().unwrap_or(false);
            } else {
                t.priorities = serde_json::from_value(request["priorities"].clone())
                    .map_err(|e| e.to_string())?;
            }
            drop(record);
            self.persist_records().await.map_err(|e| e.to_string())?;
            self.emit_record(&*task.record.read().await);
        }
        Ok(value)
    }

    async fn check_torrent_path(&self, path: &Path) -> Result<(), String> {
        let available = self
            .torrent_engine
            .call(json!({"op":"pathAvailable", "path":path}))
            .await?;
        if available != json!(true) {
            return Err("A torrent owns this payload path. Choose another name or folder.".into());
        }
        Ok(())
    }

    async fn validate_torrent_storage(
        &self,
        root: &Path,
        metadata: &TorrentMetadata,
        allow_existing: bool,
    ) -> Result<(), String> {
        validate_torrent_destination(root, metadata, allow_existing).await?;
        let http_paths = self
            .list()
            .await
            .into_iter()
            .filter(|r| r.torrent.is_none())
            .map(|r| storage_path_key(Path::new(&r.destination)))
            .collect::<std::collections::BTreeSet<_>>();
        if metadata.files.iter().any(|file| {
            let path = root.join(&file.path);
            let key = storage_path_key(&path);
            let prefix = format!("{key}/");
            path.ancestors()
                .any(|ancestor| http_paths.contains(&storage_path_key(ancestor)))
                || http_paths
                    .range(prefix.clone()..)
                    .next()
                    .is_some_and(|path| path.starts_with(&prefix))
        }) {
            return Err("An HTTP transfer owns this payload path. Choose another folder.".into());
        }
        Ok(())
    }

    async fn remove_torrent(&self, id: Uuid, delete_file: bool) -> Result<(), String> {
        let _dispatch = self.dispatch_lock.lock().await;
        self.reject_diagnostics()?;
        let task = self.task(id).await?;
        let record = task.record.read().await.clone();
        // Removing history needs no live handle or metadata. Payload deletion does.
        let metadata = if delete_file {
            self.torrent_engine
                .call(json!({"op":"pause", "id":id}))
                .await?;
            let details = self
                .torrent_engine
                .call(json!({"op":"details", "id":id}))
                .await?;
            let metadata: TorrentMetadata = serde_json::from_value(details["metadata"].clone())
                .map_err(|_| "Cannot verify torrent payload paths. Remove the history entry without deleting files.".to_string())?;
            validate_torrent_destination(Path::new(&record.destination), &metadata, true).await?;
            Some(metadata)
        } else {
            None
        };
        task.running.store(false, Ordering::Release);
        task.paused.store(true, Ordering::Release);
        {
            let mut paused = task.record.write().await;
            paused.status = DownloadStatus::Paused;
            paused.speed_bps = 0;
            paused.torrent.as_mut().unwrap().upload_speed_bps = 0;
            self.emit_record(&paused);
        }
        let root = PathBuf::from(&record.destination);
        self.torrent_engine
            .call(json!({"op":"remove", "id":id}))
            .await?;
        if let Some(metadata) = metadata {
            for file in &metadata.files {
                let path = root.join(&file.path);
                match fs::remove_file(&path).await {
                    Ok(_) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => {
                        let error = format!("Could not delete {}: {e}", file.path);
                        // Keep a recoverable paused job if a file is locked or read-only.
                        // Recheck storage: preceding files may already have been deleted.
                        let torrent = record.torrent.as_ref().unwrap();
                        let restored: Result<(), String> = async {
                            self.torrent_engine.call(json!({"op":"add", "id":id,
                                "source":torrent.metadata_path, "destination":record.destination,
                                "priorities":torrent.priorities, "config":self.settings.read().await.torrent})).await?;
                            self.torrent_engine.call(json!({"op":"limit", "id":id,
                                "downloadLimit":record.speed_limit_bps.min(i32::MAX as u64)})).await?;
                            self.torrent_engine.call(json!({"op":"sequential", "id":id,
                                "enabled":torrent.sequential})).await?;
                            Ok(())
                        }.await;
                        let mut paused = task.record.write().await;
                        paused.error = Some(match restored {
                            Ok(_) => error.clone(),
                            Err(e) => format!("{error}. Reload failed: {e}"),
                        });
                        self.emit_record(&paused);
                        drop(paused);
                        self.persist_records().await.map_err(|e| e.to_string())?;
                        return Err(error);
                    }
                }
            }
        }
        self.tasks.write().await.remove(&id);
        self.persist_records().await.map_err(|e| e.to_string())?;
        let _ = fs::remove_file(self.data_dir.join("torrents").join(format!("{id}.torrent"))).await;
        let _ = fs::remove_file(self.data_dir.join("torrents").join(format!("{id}.resume"))).await;
        self.emit_removed(id);
        Ok(())
    }

    async fn apply_torrent_budget(&self) -> Result<(), String> {
        #[cfg(feature = "test-tools")]
        if crate::platform::test_root()?
            .is_some_and(|root| root.join("reject-configuration").exists())
        {
            return Err("Injected native configuration failure.".into());
        }
        let mut previous = self.torrent_configuration.lock().await;
        let settings = self.settings.read().await.clone();
        let records = self.list().await;
        let demand = |r: &&DownloadRecord| {
            matches!(
                r.status,
                DownloadStatus::Connecting
                    | DownloadStatus::Downloading
                    | DownloadStatus::Stalled
                    | DownloadStatus::Checking
            )
        };
        let http = records.iter().filter(demand).any(|r| r.torrent.is_none());
        let torrent = records
            .iter()
            .filter(demand)
            .any(|r| r.torrent.as_ref().is_some_and(|t| !t.selected_ready))
            || !self.torrent_imports.read().await.is_empty();
        let (http_budget, torrent_budget) = {
            let mut broker = self.bandwidth_broker.lock().unwrap();
            let limit = settings.speed_limit_bps;
            if broker.1 != limit || broker.2 != (http, torrent) {
                *broker = (
                    Instant::now(),
                    limit,
                    (http, torrent),
                    download_budgets(limit, http, torrent),
                );
            } else if limit > 0 && http && torrent && broker.0.elapsed() >= Duration::from_secs(2) {
                let rate = |native: bool| {
                    records
                        .iter()
                        .filter(|r| r.torrent.is_some() == native)
                        .map(|r| r.speed_bps)
                        .sum()
                };
                broker.3 = rebalance_download_budgets(limit, broker.3, (rate(false), rate(true)));
                broker.0 = Instant::now();
            }
            broker.3
        };
        self.limiter.set_limit(http_budget);
        if !records.iter().any(|r| r.torrent.is_some())
            && self.torrent_imports.read().await.is_empty()
        {
            return Ok(());
        }
        let mut config = serde_json::to_value(&settings.torrent).map_err(|e| e.to_string())?;
        config["op"] = json!("configure");
        config["downloadLimit"] = json!(torrent_budget.min(i32::MAX as u64));
        config["uploadLimit"] = json!(settings.torrent.upload_limit_bps.min(i32::MAX as u64));
        if *previous != config {
            self.torrent_engine.call(config.clone()).await?;
            *previous = config;
        }
        Ok(())
    }

    async fn poll_torrents(&self) -> Result<(), String> {
        if !self.tasks.read().await.values().any(|t| {
            t.record
                .try_read()
                .ok()
                .is_some_and(|r| r.torrent.is_some())
        }) && self.torrent_imports.read().await.is_empty()
        {
            return Ok(());
        }
        let poll = self.torrent_engine.call(json!({"op":"poll"})).await?;
        let mut structural = false;
        for event in poll["events"].as_array().into_iter().flatten() {
            let Some(id) = event["id"].as_str().and_then(|s| Uuid::parse_str(s).ok()) else {
                continue;
            };
            if event["type"] == "metadata" {
                let metadata: TorrentMetadata =
                    serde_json::from_value(event["metadata"].clone()).map_err(|e| e.to_string())?;
                if let Some(import) = self.torrent_imports.write().await.get_mut(&id) {
                    import.metadata = Some(metadata);
                }
            } else if let Ok(task) = self.task(id).await {
                let mut record = task.record.write().await;
                if event["type"] == "error" {
                    record.status = DownloadStatus::Failed;
                    record.error = event["message"].as_str().map(str::to_owned);
                    task.running.store(false, Ordering::Release);
                    let _ = self
                        .torrent_engine
                        .call(json!({"op":"pause", "id":id}))
                        .await;
                } else if event["type"] == "checkpointError" {
                    record.error = Some(format!("Resume checkpoint was not saved: {}. Previous checkpoint was preserved; retry checkpoint or verify after restart.", event["message"].as_str().unwrap_or("native save failed")));
                } else if event["type"] == "moved" {
                    record.destination = event["path"]
                        .as_str()
                        .unwrap_or(&record.destination)
                        .to_owned();
                }
                self.emit_record(&record);
                structural = true;
            }
        }
        let mut updates = Vec::new();
        for s in poll["states"].as_array().into_iter().flatten() {
            let Some(id) = s["id"].as_str().and_then(|s| Uuid::parse_str(s).ok()) else {
                continue;
            };
            let Ok(task) = self.task(id).await else {
                continue;
            };
            let mut record = task.record.write().await;
            task.health.torrent(
                serde_json::from_value::<crate::health::TorrentHealth>(s["health"].clone()).ok(),
            );
            let old = record.status.clone();
            let before = record.clone();
            let number = |key: &str| s[key].as_u64().unwrap_or(0);
            let verified = s["verified"].as_bool().unwrap_or(true);
            if verified {
                record.total_bytes = Some(number("wanted"));
                record.downloaded_bytes = number("downloaded");
            }
            record.speed_bps = if task.running.load(Ordering::Acquire) {
                number("downloadSpeed")
            } else {
                0
            };
            record.connections = number("peers") as usize;
            record.eta_seconds = number("wanted")
                .saturating_sub(number("downloaded"))
                .checked_div(record.speed_bps);
            let t = record.torrent.as_mut().unwrap();
            t.uploaded_bytes = number("uploaded");
            t.all_downloaded_bytes = number("allDownloaded");
            t.upload_speed_bps = if task.running.load(Ordering::Acquire) {
                number("uploadSpeed")
            } else {
                0
            };
            t.peers = number("peers") as usize;
            t.seeds = number("seeds") as usize;
            t.active_seconds = number("activeSeconds");
            t.seed_seconds = number("seedSeconds");
            let ready = if verified {
                s["finished"].as_bool().unwrap_or(false)
            } else {
                t.selected_ready
            };
            structural |= ready != t.selected_ready;
            t.selected_ready = ready;
            let goal = ready
                && ((t.ratio_limit > 0.0
                    && t.uploaded_bytes as f64
                        >= t.all_downloaded_bytes.max(number("wanted")).max(1) as f64
                            * t.ratio_limit)
                    || (t.seed_time_limit > 0 && t.seed_seconds >= t.seed_time_limit));
            if task.running.load(Ordering::Acquire) {
                if goal {
                    self.torrent_engine
                        .call(json!({"op":"pause", "id":id}))
                        .await?;
                    task.running.store(false, Ordering::Release);
                    task.paused.store(true, Ordering::Release);
                    record.status = DownloadStatus::Completed;
                    record.speed_bps = 0;
                    record.torrent.as_mut().unwrap().upload_speed_bps = 0;
                } else {
                    record.status = match s["state"].as_str().unwrap_or("downloading") {
                        "checking" => DownloadStatus::Checking,
                        "metadata" => DownloadStatus::Metadata,
                        "stalled" => DownloadStatus::Stalled,
                        "seeding" => DownloadStatus::Seeding,
                        "failed" => {
                            record.error = s["error"].as_str().map(str::to_owned);
                            DownloadStatus::Failed
                        }
                        "paused" => record.status.clone(),
                        _ => DownloadStatus::Downloading,
                    };
                }
            }
            if ready && record.finished_at.is_none() {
                record.finished_at = Some(Utc::now());
                structural = true;
            }
            structural |= record.status != old;
            task.health.activity(activity(&record));
            self.observe_analytics(&task, &record);
            if *record != before {
                updates.push(record.clone());
            }
        }
        if !updates.is_empty() {
            let _ = self.app.emit(
                "fetchrail://torrent-updated",
                updates
                    .into_iter()
                    .map(DownloadRecord::public_view)
                    .collect::<Vec<_>>(),
            );
        }
        let checkpoint =
            self.torrent_checkpoint.lock().unwrap().elapsed() > Duration::from_secs(30);
        if checkpoint {
            match self.torrent_engine.call(json!({"op":"checkpoint"})).await {
                Ok(_) => *self.torrent_checkpoint.lock().unwrap() = Instant::now(),
                Err(error) => {
                    for task in self.tasks.read().await.values() {
                        if task.record.read().await.torrent.is_some() {
                            task.health.checkpoint_submission_failed();
                        }
                    }
                    return Err(format!("Torrent checkpoint submission failed; it will retry on the next poll: {error}"));
                }
            }
        }
        if structural || checkpoint {
            self.persist_records().await.map_err(|e| e.to_string())?;
            for task in self.tasks.read().await.values() {
                let record = task.record.read().await;
                if record.torrent.is_some() {
                    self.observe_quality(task, &record);
                }
            }
        }
        let expired = self
            .torrent_imports
            .read()
            .await
            .iter()
            .filter(|(_, import)| {
                import.started.elapsed()
                    > Duration::from_secs(if import.metadata.is_none() { 120 } else { 600 })
            })
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in expired {
            self.cancel_torrent_import(id).await?;
        }
        Ok(())
    }

    pub async fn completion_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.completion_lock.lock().await
    }

    pub async fn prepare_power_action(self: &Arc<Self>) -> Result<Vec<Uuid>, String> {
        self.reject_diagnostics()?;
        self.dispatch_suspended.store(true, Ordering::Release);
        let mut paused = Vec::new();
        let result = async {
            {
                let _dispatch = self.dispatch_lock.lock().await;
                self.reject_diagnostics()?;
                for record in self
                    .list()
                    .await
                    .into_iter()
                    .filter(|r| r.status.is_active() && r.status != DownloadStatus::Merging)
                {
                    self.task(record.id)
                        .await?
                        .power_resume
                        .store(true, Ordering::Release);
                    paused.push(record.id);
                    self.pause_inner(record.id).await?;
                }
            }
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let mut busy = false;
                for task in self.tasks.read().await.values() {
                    let record = task.record.read().await;
                    busy |= record.status.is_active()
                        || (record.status != DownloadStatus::Completed
                            && task.running.load(Ordering::Acquire));
                }
                if !busy {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(
                        "Timed out preparing the power action; the app remains open.".to_string(),
                    );
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            self.torrent_engine
                .call(json!({"op":"checkpoint", "wait":true}))
                .await?;
            self.persist_records().await.map_err(|e| e.to_string())
        }
        .await;
        if let Err(error) = result {
            self.recover_power_action(paused).await;
            return Err(error);
        }
        Ok(paused)
    }

    pub async fn recover_power_action(self: &Arc<Self>, paused: Vec<Uuid>) {
        if self.closing.load(Ordering::Acquire) {
            return;
        }
        for id in paused {
            let Ok(task) = self.task(id).await else {
                continue;
            };
            let manager = self.clone();
            let recover = async move {
                while task.running.load(Ordering::Acquire)
                    && !manager.closing.load(Ordering::Acquire)
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                let paused = task.record.read().await.status == DownloadStatus::Paused;
                if !manager.closing.load(Ordering::Acquire)
                    && task.power_resume.swap(false, Ordering::AcqRel)
                    && paused
                {
                    let _ = manager.resume(id).await;
                }
            };
            tauri::async_runtime::spawn(recover);
        }
        self.resume_dispatch();
    }

    pub async fn shutdown(&self) {
        self.closing.store(true, Ordering::Release);
        if tokio::time::timeout(Duration::from_secs(65), self.shutdown_inner())
            .await
            .is_err()
        {
            eprintln!("Shutdown deadline reached; native recovery remains marked unclean.");
        }
    }

    async fn shutdown_inner(&self) {
        self.dispatch_suspended.store(true, Ordering::Release);
        #[cfg(windows)]
        crate::platform::shutdown_attachment_workers();
        self.performance.stop().await;
        let analytics = self.analytics.clone();
        if let Ok(Err(error)) =
            tokio::task::spawn_blocking(move || analytics.quality.checkpoint_delivery()).await
        {
            eprintln!("{error}");
        }
        {
            let _dispatch = self.dispatch_lock.lock().await;
            self.diagnostics.cancel();
            self.diagnostics.cancel_share();
        }
        let began = Instant::now();
        while (self.diagnostics.active() || self.diagnostics.snapshot().sharing == "sending")
            && began.elapsed() < Duration::from_secs(15)
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let imports = self
            .torrent_imports
            .read()
            .await
            .keys()
            .copied()
            .collect::<Vec<_>>();
        for id in imports {
            let _ = self.cancel_torrent_import(id).await;
        }
        let dispatch = self.dispatch_lock.lock().await;
        let tasks = self
            .tasks
            .read()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut active_http = Vec::new();
        for task in &tasks {
            let mut record = task.record.write().await;
            if record.torrent.is_none() && record.status.is_active() {
                active_http.push(task.clone());
            }
            if record.torrent.is_some() && record.status.is_active() {
                task.running.store(false, Ordering::Release);
                task.paused.store(true, Ordering::Release);
                record.status = DownloadStatus::Paused;
                record.speed_bps = 0;
            } else if record.torrent.is_none()
                && record.status.is_active()
                && record.status != DownloadStatus::Merging
            {
                task.paused.store(true, Ordering::Release);
                task.cancel();
                record.status = DownloadStatus::Paused;
                record.speed_bps = 0;
                record.eta_seconds = None;
            }
        }
        // A merging task needs this lock to publish. Dispatch remains suspended
        // and closing, so release admission serialization before waiting for it.
        drop(dispatch);
        #[cfg(feature = "test-tools")]
        if active_http.iter().any(|task| task.trace.is_some())
            && std::env::var("FETCHRAIL_TEST_HOLD_FINALIZATION").is_ok_and(|value| value == "1")
        {
            if let Ok(Some(root)) = crate::platform::test_root() {
                if fs::try_exists(root.join("hold-finalization"))
                    .await
                    .unwrap_or(false)
                {
                    let result = async {
                        let mut ready = fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(root.join("shutdown-drain-ready"))
                            .await?;
                        ready.write_all(b"ready").await
                    }
                    .await;
                    if result.is_err() {
                        eprintln!("Could not record isolated shutdown drain readiness.");
                    }
                }
            }
        }
        // Cancellation flushes buffered part bytes before the final persisted snapshot.
        let deadline = Instant::now() + Duration::from_secs(30);
        while active_http
            .iter()
            .any(|task| task.running.load(Ordering::Acquire))
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let records = self.list().await;
        for record in records.iter().filter(|r| r.torrent.is_some()) {
            let _ = self
                .torrent_engine
                .call(json!({"op":"pause", "id":record.id}))
                .await;
        }
        let checkpoint = self
            .torrent_engine
            .call(json!({"op":"checkpoint", "wait":true}))
            .await;
        if let Err(error) = &checkpoint {
            eprintln!("Torrent shutdown checkpoint: {error}");
        }
        let _ = self.torrent_engine.call(json!({"op":"poll"})).await;
        if self.persist_records().await.is_ok() && checkpoint.is_ok() {
            let _ = self.torrent_engine.call(json!({"op":"clean"})).await;
        }
        // Merging HTTP work may complete while shutdown drains it. Persist its
        // terminal counters after that drain, not just the earlier snapshot.
        let analytics = self.analytics.clone();
        if let Ok(Err(error)) =
            tokio::task::spawn_blocking(move || analytics.quality.checkpoint_delivery()).await
        {
            eprintln!("{error}");
        }
    }

    async fn add_inner(
        self: &Arc<Self>,
        request: AddDownloadRequest,
        persist: bool,
    ) -> Result<DownloadRecord, String> {
        let parsed = Url::parse(request.url.trim()).map_err(|error| error.to_string())?;
        if !matches!(
            parsed.scheme(),
            "http" | "https" | "ftp" | "ftps" | "ftpes" | "sftp"
        ) || parsed.host_str().is_none()
        {
            return Err(
                "Only HTTP, HTTPS, FTP, FTPS, FTPES and SFTP file URLs are supported.".into(),
            );
        }
        if remote_transport::is_remote_url(&parsed)
            && (request.handoff_id.is_some() || request.request_context.is_some())
        {
            return Err(
                "FTP and SFTP downloads must be added directly, outside a browser handoff.".into(),
            );
        }
        if remote_transport::is_remote_url(&parsed) {
            remote_transport::validate_url(&parsed)?;
        }
        context_headers(request.request_context.as_ref()).map_err(|error| error.to_string())?;
        let expected_sha256 = normalize_sha256(request.expected_sha256.as_deref())?;
        if request
            .metalink_size
            .is_some_and(|size| size == 0 || size > 9_007_199_254_740_991)
            || (request.metalink_size.is_some() && expected_sha256.is_none())
        {
            return Err(
                "Metalink file size requires a positive safe integer and a trusted SHA-256.".into(),
            );
        }
        let raw_mirrors = request.mirror_urls.as_deref().unwrap_or(&[]);
        if raw_mirrors.len() > 7 {
            return Err("At most seven alternative mirrors may be added to one download.".into());
        }
        if !raw_mirrors.is_empty()
            && (expected_sha256.is_none()
                || request.handoff_id.is_some()
                || request.request_context.is_some()
                || !matches!(parsed.scheme(), "http" | "https")
                || !parsed.username().is_empty()
                || parsed.password().is_some())
        {
            return Err("Multi-mirror HTTP(S) downloads require one trusted SHA-256 and cannot use browser sessions or embedded credentials.".into());
        }
        let mut mirror_urls = Vec::new();
        let mut mirror_seen = HashSet::from([parsed.to_string()]);
        for raw in raw_mirrors {
            let url = crate::metalink::validate_mirror_url(raw, true)?;
            if !mirror_seen.insert(url.to_string()) {
                return Err("Use each mirror URL only once.".into());
            }
            mirror_urls.push(url);
        }
        if let Some(key) = &request.handoff_id {
            if let Some(record) = self
                .list()
                .await
                .into_iter()
                .find(|r| r.extra.get("handoffId").and_then(|v| v.as_str()) == Some(key))
            {
                if record.url != parsed.as_str()
                    || record.expected_sha256 != expected_sha256
                    || record.status == DownloadStatus::Cancelled
                {
                    return Err("Handoff was rolled back or its resource changed.".into());
                }
                return Ok(record);
            }
        }

        let settings = self.settings.read().await.clone();
        if request
            .connections
            .is_some_and(|count| !(1..=32).contains(&count))
        {
            return Err("Connections must be between 1 and 32.".into());
        }
        let requested_queue = request
            .queue
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("Default")
            .to_string();
        let queue = self
            .canonical_queue_name(&requested_queue)
            .await
            .ok_or_else(|| format!("Queue '{requested_queue}' does not exist."))?;
        let requested_name = request
            .file_name
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| name_from_url(&parsed));
        let file_name = safe_file_name(&requested_name);
        let directory = request
            .directory
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| settings.folder_for(&file_name));
        self.check_torrent_path(&directory.join(&file_name)).await?;
        fs::create_dir_all(&directory)
            .await
            .map_err(|error| format!("Could not create destination directory: {error}"))?;
        let destination = unique_destination(&directory, &file_name).await;
        self.check_torrent_path(&destination).await?;
        let id = Uuid::new_v4();
        let start_paused = request.start_paused.unwrap_or(false);
        let provisional = request.handoff_id.is_some();
        let scheduled_for = request.scheduled_for;
        let status = if start_paused {
            DownloadStatus::Paused
        } else if scheduled_for.is_some_and(|when| when > Utc::now()) {
            DownloadStatus::Scheduled
        } else {
            DownloadStatus::Queued
        };
        let mut record = DownloadRecord {
            torrent: None,
            id,
            extra: request
                .handoff_id
                .map(|key| {
                    std::collections::BTreeMap::from([
                        ("handoffId".into(), json!(key)),
                        ("handoffCommitted".into(), json!(false)),
                    ])
                })
                .unwrap_or_default(),
            expected_sha256,
            url: parsed.to_string(),
            file_name: destination
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or(&file_name)
                .to_owned(),
            destination: destination.to_string_lossy().to_string(),
            status,
            total_bytes: request.expected_bytes,
            downloaded_bytes: 0,
            merged_bytes: 0,
            speed_bps: 0,
            eta_seconds: None,
            connections: request
                .connections
                .unwrap_or(settings.connections_per_download),
            requested_connections: Some(
                request
                    .connections
                    .unwrap_or(settings.connections_per_download),
            ),
            connections_manual: request.connections.is_some(),
            error: provisional.then(|| "Waiting for browser ownership. Recover or return this transfer using the browser companion.".into()),
            created_at: Utc::now(),
            finished_at: None,
            queue,
            scheduled_for,
            segments: Vec::new(),
            name_locked: false,
            speed_limit_bps: request.speed_limit_bps.unwrap_or(0),
            resume_supported: None,
            completion_options: Default::default(),
            progress_requested: false,
        };

        if !mirror_urls.is_empty() {
            record
                .extra
                .insert("mirrorCount".into(), json!(1 + mirror_urls.len()));
        }
        if let Some(size) = request.metalink_size {
            record.extra.insert("metalinkSize".into(), json!(size));
        }

        let task = Arc::new(DownloadTask::new(
            record.clone(),
            request.request_context,
            self.analytics.prepare(),
            self.analytics.quality.prepare(),
        ));
        *task.mirror_urls.lock().unwrap() = mirror_urls;
        self.tasks.write().await.insert(id, task.clone());
        if persist {
            if let Err(error) = self.persist_records().await {
                self.tasks.write().await.remove(&id);
                return Err(error.to_string());
            }
            self.register_analytics(&record).await;
            self.emit_record(&record);
            self.dispatch_wake.notify_one();
        }
        Ok(record)
    }

    pub async fn add_batch(
        self: &Arc<Self>,
        requests: Vec<AddDownloadRequest>,
    ) -> Result<BatchDownloadResult, String> {
        self.reject_diagnostics()?;
        if requests.is_empty() || requests.len() > 1000 {
            return Err("Choose between 1 and 1,000 downloads.".into());
        }
        // Keep dispatch from observing a partially added batch.
        let _dispatch = self.dispatch_lock.lock().await;
        self.reject_diagnostics()?;
        let mut result = BatchDownloadResult {
            accepted: Vec::new(),
            errors: Vec::new(),
        };
        let mut seen = std::collections::HashSet::new();
        for (index, mut request) in requests.into_iter().enumerate() {
            if let Ok(mut url) = Url::parse(request.url.trim()) {
                url.set_fragment(None);
                request.url = url.to_string();
                if !seen.insert(request.url.clone()) {
                    continue;
                }
            }
            match self.add_inner(request, false).await {
                Ok(record) => result.accepted.push(record),
                Err(message) => result.errors.push(BatchDownloadError { index, message }),
            }
        }
        if let Err(error) = self.persist_records().await {
            let mut tasks = self.tasks.write().await;
            for record in &result.accepted {
                tasks.remove(&record.id);
            }
            return Err(error.to_string());
        }
        if !result.accepted.is_empty() {
            self.analytics.feature("batch");
        }
        for record in &result.accepted {
            self.register_analytics(record).await;
            self.emit_record(record);
        }
        self.dispatch_wake.notify_one();
        Ok(result)
    }

    pub async fn set_speed_limit(&self, id: Uuid, limit: u64) -> Result<DownloadRecord, String> {
        let task = self.task(id).await?;
        if task.record.read().await.torrent.is_some() {
            self.torrent_engine
                .call(json!({"op":"limit", "id":id, "downloadLimit":limit.min(i32::MAX as u64)}))
                .await?;
        }
        let snapshot = {
            let mut record = task.record.write().await;
            record.speed_limit_bps = limit;
            task.limiter.set_limit(limit);
            if limit > 0 {
                if let Some(policy) = task
                    .performance
                    .lock()
                    .expect("task performance poisoned")
                    .as_ref()
                {
                    policy.set_eligible(false);
                }
            }
            record.clone()
        };
        self.persist_records()
            .await
            .map_err(|error| error.to_string())?;
        self.analytics.feature("speed_limit");
        self.emit_record(&snapshot);
        Ok(snapshot)
    }

    pub async fn validate_browser_download(
        &self,
        url: &str,
        expected_bytes: Option<u64>,
        expected_mime: Option<&str>,
        expected_etag: Option<&str>,
        context: Option<&BrowserRequestContext>,
        reservation: Option<&str>,
    ) -> Result<BrowserVerification, String> {
        let operation = self
            .operation_health
            .start(crate::health::Context::BrowserVerification);
        let result = {
            let span = operation.health.guard(crate::health::Phase::Probe);
            let result = self
                .validate_browser_download_observed(
                    url,
                    expected_bytes,
                    expected_mime,
                    expected_etag,
                    context,
                    &operation.health,
                    reservation,
                )
                .await;
            span.observe(&result);
            result
        };
        self.operation_health.finish(operation, result.is_err());
        result
    }
    #[allow(clippy::too_many_arguments)]
    async fn validate_browser_download_observed(
        &self,
        url: &str,
        expected_bytes: Option<u64>,
        expected_mime: Option<&str>,
        expected_etag: Option<&str>,
        context: Option<&BrowserRequestContext>,
        health: &crate::health::Health,
        reservation: Option<&str>,
    ) -> Result<BrowserVerification, String> {
        // Verify a replayable GET before the extension gives up its browser transfer.
        let _headers = health.guard(crate::health::Phase::Headers);
        let cancel = CancellationToken::new();
        // Retain the verified GET and admission permits for the actual transfer.
        // Never probe and discard a single-use response body.
        let response = tokio::time::timeout(
            Duration::from_secs(15),
            send_admitted_with_pool(
                &self.client,
                self.client
                    .get(url)
                    .headers(context_headers(context).map_err(|e| e.to_string())?)
                    .header(header::ACCEPT, "*/*")
                    .header(ACCEPT_ENCODING, "identity"),
                &cancel,
                0,
                Some(health),
                reservation.map(|key| (self, key)),
                #[cfg(feature = "test-tools")]
                None,
            ),
        )
        .await
        .map_err(|_| "Browser download verification timed out.")?
        .map_err(|e| e.to_string())?;
        let (response, origin, global) = response;
        drop(_headers);
        Self::verify_browser_response(
            (response, origin, global),
            expected_bytes,
            expected_mime,
            expected_etag,
            health,
        )
    }

    pub(crate) fn verify_browser_response(
        (response, origin, global): VerifiedResponse,
        expected_bytes: Option<u64>,
        expected_mime: Option<&str>,
        expected_etag: Option<&str>,
        health: &crate::health::Health,
    ) -> Result<BrowserVerification, String> {
        health.protocol(response.version());
        if matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) {
            return Err("This download requires browser sign-in or site access. Turn on Use my browser session in Options, or finish it in the browser.".into());
        }
        if response.status() != StatusCode::OK {
            return Err(format!(
                "The server returned HTTP {} during verification. Finish it in the browser.",
                response.status().as_u16()
            ));
        }
        reject_html_page(response.headers()).map_err(|e| e.to_string())?;
        if response
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| !v.is_empty() && !v.eq_ignore_ascii_case("identity"))
        {
            return Err(
                "Encoded responses must finish in the browser to preserve the decoded bytes."
                    .into(),
            );
        }
        let total = content_length_from_headers(response.headers());
        if expected_bytes.is_some_and(|n| n > 0) && total.is_some() && expected_bytes != total {
            return Err(
                "The server returned a different file size outside the browser session.".into(),
            );
        }
        let mime = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok());
        let is_attachment = response
            .headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("attachment"));
        if let Some(expected) = expected_mime.filter(|value| !value.trim().is_empty()) {
            let expected_norm = normalize_browser_mime(expected);
            let actual_norm = mime.map(normalize_browser_mime).unwrap_or_default();
            let attachment_non_html =
                is_attachment && !is_html_mime(&expected_norm) && !is_html_mime(&actual_norm);
            if !attachment_non_html && !browser_mime_compatible(expected, mime) {
                return Err(
                    "The server returned a different content type outside the browser session."
                        .into(),
                );
            }
        }
        let validator = representation_validator(response.headers());
        let mut etag_matched = false;
        if let Some(expected) = expected_etag
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let actual_raw = response
                .headers()
                .get(header::ETAG)
                .and_then(|value| value.to_str().ok())
                .map(str::trim);
            let mismatch = if let Some(expected_strong) = strong_etag_value(expected) {
                let actual_strong = strong_etag(response.headers());
                etag_matched = actual_strong.as_ref() == Some(&expected_strong);
                !etag_matched
            } else {
                etag_matched = actual_raw.is_some_and(|actual| actual == expected);
                actual_raw.is_some_and(|actual| actual != expected)
            };
            if mismatch {
                return Err("The file identity changed outside the browser session. Finish it in the browser.".into());
            }
        }
        let suggested_file_name = file_name_from_headers(response.headers());
        let known_matching_size = total.is_some_and(|n| n > 0) && total == expected_bytes;
        let verified_attachment =
            is_attachment && (total.is_some_and(|n| n > 0) || suggested_file_name.is_some());
        if validator.is_none() && !etag_matched && !known_matching_size && !verified_attachment {
            return Err(
                "This source has no stable file identity. Finish it in the browser.".into(),
            );
        }
        Ok(BrowserVerification {
            probe: ProbeResult {
                total_bytes: total.filter(|n| *n > 0),
                accepts_ranges: false,
                suggested_file_name,
                validator,
                final_url: Some(response.url().clone()),
            },
            response: (response, origin, global),
        })
    }

    /// Keeps a place for a browser capture's prompt under `key`, before the
    /// browser pauses its download (`hold` false: the place expires) or before
    /// the app's verification GET (`hold` true: until its pin). False when
    /// waiting prompts already fill the caps for the URL's site.
    pub(crate) async fn reserve_prompt(
        &self,
        key: &str,
        url: &str,
        hold: bool,
    ) -> Result<bool, String> {
        let url = Url::parse(url).map_err(|_| "Invalid download URL.".to_string())?;
        Ok(self.reserve_prompt_for_url(key, &url, hold).await)
    }

    async fn reserve_prompt_for_url(&self, key: &str, url: &Url, hold: bool) -> bool {
        let origin = url.origin().ascii_serialization();
        let expires = (!hold).then(|| std::time::Instant::now() + prompt_pins::RESERVATION_TTL);
        self.prompt_pins
            .reserve(
                key,
                &origin,
                ORIGIN_REQUEST_LIMIT.load(Ordering::Acquire),
                expires,
            )
            .await
    }

    pub(crate) fn release_prompt(&self, key: &str) {
        self.prompt_pins.release(key);
    }

    pub(crate) async fn pin_browser_verification(
        &self,
        id: Uuid,
        verification: Option<BrowserVerification>,
        prompt: bool,
        reservation: Option<&str>,
    ) -> Result<(), String> {
        let task = self.task(id).await?;
        if let Some(verification) = verification {
            let origin = verification.response.0.url().origin().ascii_serialization();
            *task.browser_verification.lock().unwrap() = Some(verification.probe);
            *task.prefetched.lock().unwrap() =
                Some(grow::Primary::new(verification.response, false));
            let admitted = self
                .prompt_pins
                .pin(
                    &task,
                    origin,
                    ORIGIN_REQUEST_LIMIT.load(Ordering::Acquire),
                    prompt,
                    reservation,
                )
                .await;
            if !admitted {
                drop(task.prefetched.lock().unwrap().take());
                return Err(PROMPTS_FULL.into());
            }
        }
        task.record
            .write()
            .await
            .extra
            .insert("handoffQualified".into(), json!(true));
        self.persist_records().await.map_err(|e| e.to_string())
    }

    pub async fn list(&self) -> Vec<DownloadRecord> {
        let tasks = self
            .tasks
            .read()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut records = Vec::with_capacity(tasks.len());
        for task in tasks {
            records.push(task.record.read().await.clone());
        }
        records.sort_by_key(|record| std::cmp::Reverse(record.created_at));
        records
    }

    pub async fn reserve_archive_extraction(&self, id: Uuid) -> Result<PathBuf, String> {
        let _persist = self.persist_lock.lock().await;
        let task = self.task(id).await?;
        let previous = task.record.read().await.clone();
        if previous.status != DownloadStatus::Completed || previous.torrent.is_some() {
            return Err("Only completed single-file downloads can be extracted.".into());
        }
        let source = PathBuf::from(&previous.destination);
        if !source
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
        {
            return Err(
                "Only completed ZIP downloads are supported by the built-in extractor.".into(),
            );
        }
        if let Some(state) = previous
            .extra
            .get("archiveExtraction")
            .and_then(|v| v.get("state"))
            .and_then(|v| v.as_str())
        {
            if matches!(state, "extracting" | "complete") {
                return Err(
                    "This archive has already been extracted or is being extracted.".into(),
                );
            }
        }
        let snapshot = {
            let mut record = task.record.write().await;
            record
                .extra
                .insert("archiveExtraction".into(), json!({"state": "extracting"}));
            record.clone()
        };
        if let Err(error) = self.persist_records_locked().await {
            *task.record.write().await = previous;
            return Err(error.to_string());
        }
        self.emit_record(&snapshot);
        Ok(source)
    }

    pub async fn complete_archive_extraction(
        &self,
        id: Uuid,
        state: serde_json::Value,
    ) -> Result<(), String> {
        let _persist = self.persist_lock.lock().await;
        let task = self.task(id).await?;
        let previous = task.record.read().await.clone();
        let snapshot = {
            let mut record = task.record.write().await;
            record.extra.insert("archiveExtraction".into(), state);
            record.clone()
        };
        if let Err(error) = self.persist_records_locked().await {
            *task.record.write().await = previous;
            return Err(error.to_string());
        }
        self.emit_record(&snapshot);
        Ok(())
    }

    pub async fn overview(&self) -> EngineOverview {
        let records = self.list().await;
        EngineOverview {
            upload_speed_bps: records
                .iter()
                .filter_map(|r| r.torrent.as_ref())
                .map(|t| t.upload_speed_bps)
                .sum(),
            seeding: records
                .iter()
                .filter(|r| r.status == DownloadStatus::Seeding)
                .count(),
            active: records
                .iter()
                .filter(|record| {
                    matches!(
                        record.status,
                        DownloadStatus::Connecting
                            | DownloadStatus::Downloading
                            | DownloadStatus::Merging
                            | DownloadStatus::Checking
                            | DownloadStatus::Metadata
                            | DownloadStatus::Stalled
                    )
                })
                .count(),
            queued: records
                .iter()
                .filter(|record| {
                    matches!(
                        record.status,
                        DownloadStatus::Queued | DownloadStatus::Scheduled
                    )
                })
                .count(),
            completed: records
                .iter()
                .filter(|record| {
                    record.status == DownloadStatus::Completed
                        || record.torrent.as_ref().is_some_and(|t| t.selected_ready)
                })
                .count(),
            failed: records
                .iter()
                .filter(|record| record.status == DownloadStatus::Failed)
                .count(),
            current_speed_bps: records
                .iter()
                .filter(|record| record.status == DownloadStatus::Downloading)
                .map(|record| record.speed_bps)
                .sum(),
        }
    }

    pub async fn pause(&self, id: Uuid) -> Result<DownloadRecord, String> {
        let _dispatch = self.dispatch_lock.lock().await;
        let task = self.task(id).await?;
        {
            let mut record = task.record.write().await;
            require_committed_handoff(&record)?;
            record.extra.remove("handoffActivationPending");
            record.extra.remove("handoffDisposition");
        }
        self.task(id)
            .await?
            .power_resume
            .store(false, Ordering::Release);
        self.pause_inner(id).await
    }

    async fn pause_inner(&self, id: Uuid) -> Result<DownloadRecord, String> {
        let task = self.task(id).await?;
        if task.record.read().await.torrent.is_some() {
            self.torrent_engine
                .call(json!({"op":"pause", "id":id}))
                .await?;
            task.running.store(false, Ordering::Release);
        }
        let snapshot = {
            let mut record = task.record.write().await;
            if matches!(
                record.status,
                DownloadStatus::Completed | DownloadStatus::Cancelled | DownloadStatus::Merging
            ) {
                return Err("This download cannot be paused.".into());
            }
            task.paused.store(true, Ordering::Release);
            task.cancel();
            record.status = DownloadStatus::Paused;
            record.speed_bps = 0;
            record.eta_seconds = None;
            if browser_delivery::is_browser_delivery(&record) {
                record
                    .extra
                    .insert("browserDeliveryControl".into(), json!("pause"));
            }
            if let Some(torrent) = &mut record.torrent {
                torrent.upload_speed_bps = 0;
            }
            record.clone()
        };
        self.persist_records()
            .await
            .map_err(|error| error.to_string())?;
        self.analytics.feature("pause");
        self.emit_record(&snapshot);
        Ok(snapshot)
    }

    pub async fn resume(self: &Arc<Self>, id: Uuid) -> Result<DownloadRecord, String> {
        self.reject_diagnostics()?;
        let _dispatch = self.dispatch_lock.lock().await;
        self.reject_diagnostics()?;
        let task = self.task(id).await?;
        if browser_delivery::is_browser_delivery(&*task.record.read().await) {
            drop(_dispatch);
            return self.resume_browser_delivery(id).await;
        }
        let persist = self.persist_lock.lock().await;
        let previous = task.record.read().await.clone();
        let snapshot = {
            let mut record = task.record.write().await;
            require_committed_handoff(&record)?;
            if !(matches!(
                record.status,
                DownloadStatus::Paused | DownloadStatus::Failed | DownloadStatus::Cancelled
            ) || record.torrent.is_some() && record.status == DownloadStatus::Completed)
                && !(record.status == DownloadStatus::Scheduled
                    && record.extra.contains_key("nextRetryAt"))
            {
                return Err("Only paused, failed or cancelled downloads can be resumed.".into());
            }
            task.cancelled.store(false, Ordering::Release);
            task.power_resume.store(false, Ordering::Release);
            task.paused.store(false, Ordering::Release);
            record.scheduled_for = None;
            record.status = DownloadStatus::Queued;
            record.error = None;
            record.finished_at = None;
            record.extra.remove("retryAttempts");
            record.extra.remove("nextRetryAt");
            record.extra.remove("failureCategory");
            record.extra.remove("handoffActivationPending");
            record.extra.remove("handoffDisposition");
            record.clone()
        };
        if let Err(error) = self.persist_records_locked().await {
            task.paused
                .store(previous.status == DownloadStatus::Paused, Ordering::Release);
            task.cancelled.store(
                previous.status == DownloadStatus::Cancelled,
                Ordering::Release,
            );
            *task.record.write().await = previous;
            return Err(error.to_string());
        }
        drop(persist);
        self.analytics.feature("resume");
        self.emit_record(&snapshot);
        self.dispatch_wake.notify_one();
        Ok(snapshot)
    }

    pub async fn cancel(&self, id: Uuid) -> Result<DownloadRecord, String> {
        let _dispatch = self.dispatch_lock.lock().await;
        let task = self.task(id).await?;
        task.prefetched.lock().unwrap().take();
        if task.record.read().await.torrent.is_some() {
            self.torrent_engine
                .call(json!({"op":"pause", "id":id}))
                .await?;
            task.running.store(false, Ordering::Release);
        }
        let mut browser_stream_key: Option<String> = None;
        let snapshot = {
            let mut record = task.record.write().await;
            if matches!(
                record.status,
                DownloadStatus::Completed | DownloadStatus::Merging
            ) {
                return Err("This download is already complete or being finalized.".into());
            }
            task.cancelled.store(true, Ordering::Release);
            task.paused.store(false, Ordering::Release);
            task.cancel();
            record.status = DownloadStatus::Cancelled;
            record.extra.remove("handoffActivationPending");
            record.extra.remove("handoffDisposition");
            if browser_delivery::is_browser_delivery(&record) {
                record
                    .extra
                    .insert("browserDeliveryControl".into(), json!("cancel"));
                record
                    .extra
                    .insert("browserDeliveryState".into(), json!("cancelled"));
                record.extra.remove("browserDeliverySourcePath");
                if let Some(key) = browser_delivery::browser_delivery_handoff_key(&record) {
                    let key_owned = key.to_owned();
                    browser_delivery::record_dismissed_delivery(
                        &self.dismissed_browser_deliveries,
                        &key_owned,
                    );
                    browser_stream_key = Some(key_owned);
                }
            }
            record.speed_bps = 0;
            record.eta_seconds = None;
            if let Some(torrent) = &mut record.torrent {
                torrent.upload_speed_bps = 0;
            }
            record.finished_at = Some(Utc::now());
            record.clone()
        };
        if let Some(key) = browser_stream_key {
            self.close_browser_stream(&key);
            browser_delivery::cleanup_browser_stream_file(&key).await;
        }
        self.persist_records()
            .await
            .map_err(|error| error.to_string())?;
        self.emit_record(&snapshot);
        Ok(snapshot)
    }

    /// Changes where a download that is not running will be saved.
    pub async fn place(
        &self,
        id: Uuid,
        directory: String,
        file_name: String,
    ) -> Result<DownloadRecord, String> {
        let _dispatch = self.dispatch_lock.lock().await;
        let task = self.task(id).await?;
        if task.record.read().await.torrent.is_some() {
            return Err("Use Move storage to relocate torrent payload files.".into());
        }
        if task.running.load(Ordering::Acquire) {
            return Err("Pause the download before changing where it is saved.".into());
        }
        let directory = PathBuf::from(directory.trim());
        if !directory.is_absolute() {
            return Err("Choose a full folder path.".into());
        }
        self.check_torrent_path(&directory.join(safe_file_name(&file_name)))
            .await?;
        fs::create_dir_all(&directory)
            .await
            .map_err(|error| format!("Could not create destination directory: {error}"))?;
        let snapshot = {
            let mut record = task.record.write().await;
            if record.status == DownloadStatus::Completed {
                return Err("Completed downloads cannot be moved.".into());
            }
            let name = safe_file_name(&file_name);
            let renamed = name != record.file_name;
            if renamed || Path::new(&record.destination).parent() != Some(directory.as_path()) {
                let destination = unique_destination(&directory, &name).await;
                self.check_torrent_path(&destination).await?;
                let part_dir = self.part_dir(&task, id);
                if fs::try_exists(part_dir.join("publication.json"))
                    .await
                    .map_err(|error| {
                        format!("Could not check publication recovery state: {error}")
                    })?
                {
                    return Err("Resume this download to finish publication recovery before changing its destination.".into());
                }
                // Retire the old destination's preparation before changing the
                // record used to establish its ownership. Transfer parts remain.
                cleanup_prepared_output(part_dir.clone(), record.clone()).await?;
                if let Err(error) = fs::remove_file(part_dir.join("merge.json")).await {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        return Err(format!("Could not retire the prepared-output checkpoint: {error}. The destination was kept; resolve the error and retry."));
                    }
                }
                crate::staging::remove_leftovers(&part_dir).await;
                if let Some(folder) = Path::new(&record.destination).parent() {
                    crate::staging::remove_leftovers(&folder.join(format!(".fetchrail-{id}")))
                        .await;
                }
                record.file_name = destination
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or(&name)
                    .to_owned();
                record.destination = destination.to_string_lossy().to_string();
                record.name_locked |= renamed;
            }
            record.clone()
        };
        self.persist_records()
            .await
            .map_err(|error| error.to_string())?;
        self.emit_record(&snapshot);
        Ok(snapshot)
    }

    pub async fn remove(&self, id: Uuid, delete_file: bool) -> Result<(), String> {
        self.remove_checked(id, delete_file, false).await
    }

    pub(crate) async fn dismiss_prompt(&self, id: Uuid) -> Result<(), String> {
        self.remove_checked(id, false, true).await
    }

    async fn remove_checked(
        &self,
        id: Uuid,
        delete_file: bool,
        pending_only: bool,
    ) -> Result<(), String> {
        let task = self.task(id).await?;
        if task.record.read().await.torrent.is_some() {
            return self.remove_torrent(id, delete_file).await;
        }
        let _dispatch = self.dispatch_lock.lock().await;
        if pending_only && task.record.read().await.status != DownloadStatus::Paused {
            return Ok(()); // A response or another window already started this file.
        }
        if task.running.load(Ordering::Acquire) {
            return Err("Pause or cancel the download before removing it.".into());
        }
        let record = task.record.read().await.clone();
        if browser_delivery::is_browser_delivery(&record) {
            if let Some(key) = browser_delivery::browser_delivery_handoff_key(&record) {
                let key_owned = key.to_owned();
                browser_delivery::record_dismissed_delivery(
                    &self.dismissed_browser_deliveries,
                    &key_owned,
                );
                self.close_browser_stream(&key_owned);
                browser_delivery::cleanup_browser_stream_file(&key_owned).await;
            }
        }
        let part_dir = self.part_dir(&task, id);
        // Do this before discarding the only ownership proof. A failed cleanup
        // leaves both the history entry and checkpoints available for retry.
        cleanup_prepared_output(part_dir.clone(), record.clone()).await?;
        if let Err(error) = fs::remove_dir_all(&part_dir).await {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(format!("Could not remove staging files at {}: {error}. Retry removal after resolving the error.", part_dir.display()));
            }
        }
        // Parts moved beside the file before the catalog recorded the move.
        if let Some(beside) = Path::new(&record.destination)
            .parent()
            .map(|folder| folder.join(format!(".fetchrail-{id}")))
            .filter(|beside| *beside != part_dir && record.torrent.is_none())
        {
            let _ = fs::remove_dir_all(&beside).await;
            crate::staging::remove_leftovers(&beside).await;
        }
        crate::staging::remove_leftovers(&part_dir).await;
        if delete_file && record.status == DownloadStatus::Completed {
            if let Err(error) = fs::remove_file(&record.destination).await {
                if error.kind() != std::io::ErrorKind::NotFound {
                    return Err(format!("Could not delete {}: {error}. The download remains in history so you can retry.", record.destination));
                }
            }
        }
        let _persist = self.persist_lock.lock().await;
        self.persist_records_excluding_locked(Some(id))
            .await
            .map_err(|error| error.to_string())?;
        self.tasks.write().await.remove(&id);
        self.emit_removed(id);
        Ok(())
    }

    pub async fn settings(&self) -> DownloadSettings {
        self.settings.read().await.clone()
    }

    pub async fn start_calibration(
        &self,
        options: crate::performance::Options,
    ) -> Result<crate::performance::Status, String> {
        let _dispatch = self.dispatch_lock.lock().await;
        if self.diagnostics.active() || self.diagnostics.snapshot().sharing == "sending" {
            return Err("Finish or cancel Diagnostics and sharing before calibrating.".into());
        }
        self.reject_active_update()?;
        if self.dispatch_suspended.load(Ordering::Acquire) {
            return Err("The app is shutting down.".into());
        }
        for task in self.tasks.read().await.values() {
            if task.running.load(Ordering::Acquire) || task.record.read().await.status.is_active() {
                return Err("Pause active downloads and torrent seeding before testing. Queued downloads will wait until the test finishes.".into());
            }
        }
        self.performance.start(
            PathBuf::from(self.settings.read().await.default_download_dir.clone()),
            options,
        )
    }

    pub async fn apply_calibration(&self, id: Uuid) -> Result<DownloadSettings, String> {
        let settings = self.settings().await;
        let hardware =
            crate::performance_platform::snapshot(Path::new(&settings.default_download_dir)).0;
        let _ = self.performance.apply(id, &hardware)?;
        self.patch_settings(json!({"performanceAuto":true})).await
    }

    /// Move files already in the default Downloads folder according to the saved
    /// category rules, or move them back out of configured category folders.
    pub async fn organize_existing_downloads(
        &self,
        mode: OrganizeMode,
    ) -> Result<OrganizeReport, String> {
        // New download creation and filename reassignment must not race the scan.
        let _dispatch = self.dispatch_lock.lock().await;
        self.reject_diagnostics()?;
        let settings = self.settings.read().await.clone();
        if matches!(mode, OrganizeMode::Flatten) && settings.sort_into_category_folders {
            return Err(
                "Turn off automatic category folders and save settings before moving files back."
                    .into(),
            );
        }

        let records = self.list().await;
        let root = organize::path_key(Path::new(&settings.default_download_dir));
        let mut protected = HashSet::new();
        let mut completed = HashMap::<PathBuf, Vec<Uuid>>::new();
        for record in &records {
            let path = organize::path_key(Path::new(&record.destination));
            if record.torrent.is_some() {
                if root.starts_with(&path) || path.starts_with(&root) {
                    let details = self
                        .torrent_engine
                        .call(json!({"op":"details", "id":record.id}))
                        .await
                        .map_err(|error| {
                            format!("Could not check torrent files before organizing: {error}")
                        })?;
                    let metadata: TorrentMetadata =
                        serde_json::from_value(details["metadata"].clone()).map_err(|error| {
                            format!("Could not check torrent files before organizing: {error}")
                        })?;
                    for file in metadata.files {
                        protected.insert(organize::path_key(&path.join(file.path)));
                    }
                }
            } else if record.status == DownloadStatus::Completed {
                completed.entry(path).or_default().push(record.id);
            } else {
                protected.insert(path);
            }
        }

        let result = tauri::async_runtime::spawn_blocking(move || {
            organize::organize_existing(&settings, &protected, mode)
        })
        .await
        .map_err(|error| format!("Could not finish organizing downloads: {error}"))??;

        if !result.moves.is_empty() {
            let tasks = self.tasks.read().await;
            let mut changed = Vec::new();
            for (source, destination) in &result.moves {
                if let Some(ids) = completed.get(&organize::path_key(source)) {
                    for id in ids {
                        if let Some(task) = tasks.get(id) {
                            let mut record = task.record.write().await;
                            if record.status != DownloadStatus::Completed {
                                continue;
                            }
                            record.destination = destination.to_string_lossy().into_owned();
                            if let Some(name) = destination.file_name() {
                                record.file_name = name.to_string_lossy().into_owned();
                            }
                            changed.push(record.clone());
                        }
                    }
                }
            }
            drop(tasks);
            if !changed.is_empty() {
                self.persist_records().await.map_err(|error| {
                    format!("Files moved, but the download history could not be saved: {error}")
                })?;
                for record in changed {
                    self.emit_record(&record);
                }
            }
        }
        Ok(result.report)
    }

    pub async fn list_queues(&self) -> Vec<QueueRecord> {
        self.queues.read().await.clone()
    }

    pub async fn create_queue(&self, name: String) -> Result<Vec<QueueRecord>, String> {
        let name = normalize_queue_name(&name)?;
        let mut queues = self.queues.write().await;
        if queues
            .iter()
            .any(|queue| queue.name.eq_ignore_ascii_case(&name))
        {
            return Err("A queue with that name already exists.".into());
        }
        queues.push(QueueRecord {
            name,
            paused: false,
            starts_at: None,
            stops_at: None,
            weekly_windows: vec![],
        });
        let snapshot = queues.clone();
        drop(queues);
        self.persist_queues()
            .await
            .map_err(|error| error.to_string())?;
        let _ = self.app.emit(QUEUES_EVENT, &snapshot);
        self.dispatch_wake.notify_one();
        Ok(snapshot)
    }

    pub async fn delete_queue(&self, name: String) -> Result<Vec<QueueRecord>, String> {
        let _dispatch = self.dispatch_lock.lock().await;
        if name.eq_ignore_ascii_case("Default") {
            return Err("The Default queue cannot be deleted.".into());
        }
        let canonical = {
            let queues = self.queues.read().await;
            queues
                .iter()
                .find(|queue| queue.name.eq_ignore_ascii_case(name.trim()))
                .map(|queue| queue.name.clone())
                .ok_or_else(|| "Queue not found.".to_string())?
        };

        let tasks = self
            .tasks
            .read()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for task in tasks {
            let mut record = task.record.write().await;
            if record.queue == canonical {
                record.queue = default_queue_name();
                self.emit_record(&record);
            }
        }

        let snapshot = {
            let mut queues = self.queues.write().await;
            queues.retain(|queue| queue.name != canonical);
            queues.clone()
        };
        self.persist_records()
            .await
            .map_err(|error| error.to_string())?;
        self.persist_queues()
            .await
            .map_err(|error| error.to_string())?;
        let _ = self.app.emit(QUEUES_EVENT, &snapshot);
        self.dispatch_wake.notify_one();
        Ok(snapshot)
    }

    pub async fn set_queue_paused(
        &self,
        name: String,
        paused: bool,
    ) -> Result<Vec<QueueRecord>, String> {
        let _dispatch = self.dispatch_lock.lock().await;
        let snapshot = {
            let mut queues = self.queues.write().await;
            let queue = queues
                .iter_mut()
                .find(|queue| queue.name.eq_ignore_ascii_case(name.trim()))
                .ok_or_else(|| "Queue not found.".to_string())?;
            queue.paused = paused;
            queues.clone()
        };
        self.persist_queues()
            .await
            .map_err(|error| error.to_string())?;
        let _ = self.app.emit(QUEUES_EVENT, &snapshot);
        if !paused {
            self.dispatch_wake.notify_one();
        }
        Ok(snapshot)
    }

    pub async fn schedule_queue(
        &self,
        name: String,
        starts_at: Option<DateTime<Utc>>,
        stops_at: Option<DateTime<Utc>>,
    ) -> Result<Vec<QueueRecord>, String> {
        let _dispatch = self.dispatch_lock.lock().await;
        if stops_at.is_some_and(|stop| stop <= starts_at.unwrap_or_else(Utc::now)) {
            return Err("The queue stop time must be after its start time.".into());
        }
        let snapshot = {
            let mut queues = self.queues.write().await;
            let queue = queues
                .iter_mut()
                .find(|queue| queue.name.eq_ignore_ascii_case(name.trim()))
                .ok_or("Queue not found.")?;
            queue.starts_at = starts_at;
            queue.stops_at = stops_at;
            queues.clone()
        };
        self.persist_queues()
            .await
            .map_err(|error| error.to_string())?;
        let _ = self.app.emit(QUEUES_EVENT, &snapshot);
        self.dispatch_wake.notify_one();
        Ok(snapshot)
    }

    pub async fn schedule_queue_weekly(
        &self,
        name: String,
        weekly_windows: Vec<WeeklyWindow>,
    ) -> Result<Vec<QueueRecord>, String> {
        if weekly_windows.len() > 14 || weekly_windows.iter().any(|window| !window.valid()) {
            return Err(
                "Use up to 14 weekly windows with valid days and different start/end times.".into(),
            );
        }
        let _dispatch = self.dispatch_lock.lock().await;
        let (snapshot, previous_windows) = {
            let mut queues = self.queues.write().await;
            let queue = queues
                .iter_mut()
                .find(|queue| queue.name.eq_ignore_ascii_case(name.trim()))
                .ok_or("Queue not found.")?;
            let previous_windows = std::mem::replace(&mut queue.weekly_windows, weekly_windows);
            (queues.clone(), previous_windows)
        };
        if let Err(error) = self.persist_queues().await {
            let mut queues = self.queues.write().await;
            if let Some(queue) = queues
                .iter_mut()
                .find(|queue| queue.name.eq_ignore_ascii_case(name.trim()))
            {
                queue.weekly_windows = previous_windows;
            }
            return Err(error.to_string());
        }
        let _ = self.app.emit(QUEUES_EVENT, &snapshot);
        self.dispatch_wake.notify_one();
        Ok(snapshot)
    }

    pub async fn set_download_priority(
        &self,
        id: Uuid,
        priority: u8,
    ) -> Result<DownloadRecord, String> {
        if priority > 4 {
            return Err("Download priority must be between 0 (Low) and 4 (Urgent).".into());
        }
        let _dispatch = self.dispatch_lock.lock().await;
        let task = self.task(id).await?;
        let _persist = self.persist_lock.lock().await;
        let previous = task.record.read().await.clone();
        if matches!(
            previous.status,
            DownloadStatus::Completed | DownloadStatus::Cancelled
        ) {
            return Err("Completed and cancelled downloads cannot change priority.".into());
        }
        let snapshot = {
            let mut record = task.record.write().await;
            if priority == 2 {
                record.extra.remove("queuePriority");
            } else {
                record.extra.insert("queuePriority".into(), json!(priority));
            }
            record.clone()
        };
        if let Err(error) = self.persist_records_locked().await {
            *task.record.write().await = previous;
            return Err(error.to_string());
        }
        self.emit_record(&snapshot);
        Ok(snapshot)
    }

    pub async fn assign_queue(&self, id: Uuid, queue: String) -> Result<DownloadRecord, String> {
        let _dispatch = self.dispatch_lock.lock().await;
        let queue = self
            .canonical_queue_name(&queue)
            .await
            .ok_or_else(|| "Queue not found.".to_string())?;
        let task = self.task(id).await?;
        if task.running.load(Ordering::Acquire) {
            return Err("Pause the download before moving it to another queue.".into());
        }
        let snapshot = {
            let mut record = task.record.write().await;
            record.queue = queue;
            record.clone()
        };
        self.persist_records()
            .await
            .map_err(|error| error.to_string())?;
        self.emit_record(&snapshot);
        Ok(snapshot)
    }

    pub async fn schedule(
        &self,
        id: Uuid,
        scheduled_for: Option<DateTime<Utc>>,
    ) -> Result<DownloadRecord, String> {
        let _dispatch = self.dispatch_lock.lock().await;
        let task = self.task(id).await?;
        let persist = self.persist_lock.lock().await;
        let previous = task.record.read().await.clone();
        require_committed_handoff(&previous)?;
        if task.running.load(Ordering::Acquire) {
            return Err("Pause the download before changing its schedule.".into());
        }
        task.cancelled.store(false, Ordering::Release);
        task.paused.store(false, Ordering::Release);
        let snapshot = {
            let mut record = task.record.write().await;
            require_committed_handoff(&record)?;
            if record.status == DownloadStatus::Completed {
                return Err("Completed downloads cannot be scheduled.".into());
            }
            record.scheduled_for = scheduled_for;
            record.status = if scheduled_for.is_some_and(|when| when > Utc::now()) {
                DownloadStatus::Scheduled
            } else {
                DownloadStatus::Queued
            };
            record.error = None;
            record.finished_at = None;
            record.extra.remove("handoffActivationPending");
            record.extra.remove("handoffDisposition");
            record.clone()
        };
        if let Err(error) = self.persist_records_locked().await {
            task.paused
                .store(previous.status == DownloadStatus::Paused, Ordering::Release);
            task.cancelled.store(
                previous.status == DownloadStatus::Cancelled,
                Ordering::Release,
            );
            *task.record.write().await = previous;
            return Err(error.to_string());
        }
        drop(persist);
        self.emit_record(&snapshot);
        if snapshot.status == DownloadStatus::Queued {
            self.dispatch_wake.notify_one();
        }
        Ok(snapshot)
    }

    /// Consent has its own command so stale full-settings drafts cannot reinstate it.
    pub async fn set_analytics_consent(&self, enabled: bool) -> Result<DownloadSettings, String> {
        let _update = self.settings_update_lock.lock().await;
        if !enabled {
            self.analytics
                .configure(&crate::analytics::Consent::choice(false));
        }
        let _persist = self.persist_lock.lock().await;
        let result = persist_analytics_choice(
            &self.settings,
            &self.analytics,
            &self.data_dir.join(SETTINGS_FILE),
            enabled,
        )
        .await;
        let _ = self.app.emit(SETTINGS_EVENT, &*self.settings.read().await);
        result
    }

    pub async fn set_quality_consent(&self, enabled: bool) -> Result<DownloadSettings, String> {
        if !enabled {
            self.analytics
                .quality
                .configure(&crate::quality::Consent::choice(false));
        }
        let _update = self.settings_update_lock.lock().await;
        let _persist = self.persist_lock.lock().await;
        let result = persist_quality_choice(
            &self.settings,
            &self.analytics.quality,
            &self.data_dir.join(SETTINGS_FILE),
            enabled,
        )
        .await;
        let _ = self.app.emit(SETTINGS_EVENT, &*self.settings.read().await);
        result
    }
    pub async fn set_local_crash_history(&self, enabled: bool) -> Result<DownloadSettings, String> {
        use crate::health_history::SaveError;
        let _update = self.settings_update_lock.lock().await;
        let mut settings = self.settings.read().await.clone();
        let was_enabled = settings.local_crash_history;
        settings.local_crash_history = enabled;
        if !enabled {
            *self.settings.write().await = settings.clone();
        }
        let _persist = self.persist_lock.lock().await;
        let result = async {
            write_json_atomic(&self.data_dir.join("local-history-choice.json"), &enabled)
                .await
                .map_err(|_| SaveError::Choice)?;
            write_settings_atomic(&self.data_dir.join(SETTINGS_FILE), &settings)
                .await
                .map_err(|_| SaveError::Choice)?;
            if !enabled {
                crate::health_history::clear(&self.data_dir).map_err(|_| SaveError::Delete)?;
            }
            Ok::<(), SaveError>(())
        }
        .await;
        if result.is_ok() {
            *self.settings.write().await = settings.clone();
            if !enabled || !was_enabled {
                self.history_save_status.lock().unwrap().cleared();
            }
        } else if let Err(error) = result {
            self.history_save_status.lock().unwrap().failed(error);
        }
        let _ = self.app.emit(SETTINGS_EVENT, &*self.settings.read().await);
        result.map_err(|error| error.message().to_string())?;
        Ok(settings)
    }
    pub fn local_history_save_status(&self) -> crate::health_history::SaveStatus {
        self.history_save_status.lock().unwrap().clone()
    }
    pub async fn local_health_history(&self) -> Result<Vec<crate::health::Report>, String> {
        use crate::health_history::SaveError;
        let _update = self.settings_update_lock.lock().await;
        let root = self.data_dir.clone();
        let result = tokio::task::spawn_blocking(move || {
            let cases = crate::health_history::load(&root, Utc::now().timestamp())
                .map_err(|_| SaveError::Read)?;
            let saved = root.join("diagnostic-history.json").exists();
            if saved {
                crate::health_history::save(&root, &cases).map_err(|_| SaveError::Save)?;
            }
            Ok::<_, SaveError>((cases.into_iter().map(|c| c.report).collect(), saved))
        })
        .await
        .unwrap_or(Err(SaveError::Worker));
        let mut status = self.history_save_status.lock().unwrap();
        match result {
            Ok((reports, saved)) => {
                if saved {
                    status.saved(Utc::now().timestamp());
                } else {
                    status.read_succeeded();
                }
                Ok(reports)
            }
            Err(error) => {
                status.failed(error);
                Err(error.message().into())
            }
        }
    }
    pub async fn clear_local_health_history(&self) -> Result<(), String> {
        use crate::health_history::SaveError;
        let _update = self.settings_update_lock.lock().await;
        let root = self.data_dir.clone();
        let result = tokio::task::spawn_blocking(move || {
            crate::health_history::clear(&root).map_err(|_| SaveError::Delete)
        })
        .await
        .unwrap_or(Err(SaveError::Worker));
        if let Err(error) = result {
            self.history_save_status.lock().unwrap().failed(error);
            return Err(error.message().into());
        }
        self.history_save_status.lock().unwrap().cleared();
        self.operation_health.clear();
        for task in self.tasks.read().await.values() {
            task.health.clear();
        }
        Ok(())
    }

    pub async fn update_settings(
        &self,
        settings: DownloadSettings,
    ) -> Result<DownloadSettings, String> {
        let _update = self.settings_update_lock.lock().await;
        self.commit_settings(settings).await
    }

    pub async fn patch_settings(
        &self,
        patch: serde_json::Value,
    ) -> Result<DownloadSettings, String> {
        let _update = self.settings_update_lock.lock().await;
        let changes = patch
            .as_object()
            .ok_or("Settings changes must be an object.")?;
        let mut value =
            serde_json::to_value(&*self.settings.read().await).map_err(|e| e.to_string())?;
        for (key, change) in changes {
            if key == "analyticsConsent" || key == "runtimeWarning" {
                return Err("Privacy consent has its own command.".into());
            }
            value[key] = change.clone();
        }
        self.commit_settings(serde_json::from_value(value).map_err(|e| e.to_string())?)
            .await
    }

    pub async fn remember_download_folder(
        &self,
        category: Option<String>,
        directory: String,
    ) -> Result<DownloadSettings, String> {
        let _update = self.settings_update_lock.lock().await;
        let mut settings = self.settings.read().await.clone();
        if let Some(name) = category {
            let rule = settings
                .categories
                .iter_mut()
                .find(|rule| rule.name == name)
                .ok_or("Category no longer exists.")?;
            rule.folder = directory;
        } else {
            settings.default_download_dir = directory;
        }
        self.commit_settings(settings).await
    }

    async fn commit_settings(
        &self,
        mut settings: DownloadSettings,
    ) -> Result<DownloadSettings, String> {
        settings.extra.remove("runtimeWarning");
        settings.preserve_analytics_consent(&*self.settings.read().await);
        let mut settings = settings.normalized();
        if settings.network_proxy.mode == crate::model::NetworkProxyMode::None {
            // Disabling proxy routing clears any leftover host/port values;
            // these are never needed for the default network route.
            settings.network_proxy = NetworkProxy::default();
        }
        // Validate before writing the settings file. Failed proxy setups must
        // never degrade to direct connections or become silently accepted.
        validated_http_proxy(&settings.network_proxy)?;
        // Turning on auto-extraction must never retroactively extract the
        // user's entire existing download history. The durable timestamp
        // only admits ZIPs completed after the user enabled this option.
        let previous = self.settings.read().await.clone();
        settings.auto_extract_since = if settings.auto_extract_zip {
            if previous.auto_extract_zip {
                previous.auto_extract_since.or_else(|| Some(Utc::now()))
            } else {
                Some(Utc::now())
            }
        } else {
            None
        };
        let path = PathBuf::from(&settings.default_download_dir);
        fs::create_dir_all(&path)
            .await
            .map_err(|error| format!("Could not use that download directory: {error}"))?;
        {
            let _persist = self.persist_lock.lock().await;
            write_settings_atomic(&self.data_dir.join(SETTINGS_FILE), &settings)
                .await
                .map_err(|error| error.to_string())?;
        }
        let previous_proxy = self.settings.read().await.network_proxy.clone();
        let prior_limit = self.settings.read().await.speed_limit_bps;
        set_origin_request_limit(settings.max_requests_per_origin);
        *self.settings.write().await = settings.clone();
        if settings.speed_limit_bps > 0 {
            for task in self.tasks.read().await.values() {
                if let Some(policy) = task
                    .performance
                    .lock()
                    .expect("task performance poisoned")
                    .as_ref()
                {
                    policy.set_eligible(false);
                }
            }
        }
        if !settings.performance_auto {
            for task in self.tasks.read().await.values() {
                if let Some(policy) = task
                    .performance
                    .lock()
                    .expect("task performance poisoned")
                    .take()
                {
                    policy.disable();
                }
            }
        }
        self.minimize_to_tray
            .store(settings.minimize_to_tray, Ordering::Release);
        // The durable desired settings are committed. Application failures are
        // warnings, not a rejected save that can cause stale clients to retry.
        let mut warnings = Vec::new();
        if settings.network_proxy != previous_proxy {
            warnings.push("HTTP/SOCKS proxy settings are saved, but require a full app restart. Until then, existing and new HTTP downloads still use the previously active network route.".into());
        }
        if let Err(error) = sync_startup_registration(settings.launch_on_start) {
            warnings.push(error);
        }
        if let Err(error) = self.apply_torrent_budget().await {
            warnings.push(format!("Torrent settings will be reconciled: {error}"));
        }
        if !warnings.is_empty() {
            settings
                .extra
                .insert("runtimeWarning".into(), json!(warnings.join(" ")));
            *self.settings.write().await = settings.clone();
        }
        if prior_limit != settings.speed_limit_bps && settings.speed_limit_bps > 0 {
            self.analytics.feature("speed_limit");
        }
        let _ = self.app.emit(SETTINGS_EVENT, &settings);
        Ok(settings)
    }

    async fn reconcile_settings(&self) {
        let Ok(_update) = self.settings_update_lock.try_lock() else {
            return;
        };
        let mut settings = self.settings.read().await.clone();
        let Some(previous) = settings.extra.remove("runtimeWarning") else {
            return;
        };
        let mut warnings = Vec::new();
        if let Err(error) = sync_startup_registration(settings.launch_on_start) {
            warnings.push(error);
        }
        if let Err(error) = self.apply_torrent_budget().await {
            warnings.push(format!("Torrent settings will be reconciled: {error}"));
        }
        if !warnings.is_empty() {
            settings
                .extra
                .insert("runtimeWarning".into(), json!(warnings.join(" ")));
        }
        if settings.extra.get("runtimeWarning") != Some(&previous) {
            *self.settings.write().await = settings.clone();
            let _ = self.app.emit(SETTINGS_EVENT, &settings);
        }
    }

    pub fn minimize_to_tray_enabled(&self) -> bool {
        self.minimize_to_tray.load(Ordering::Acquire)
    }

    pub async fn get_download(&self, id: Uuid) -> Result<DownloadRecord, String> {
        let task = self.task(id).await?;
        #[allow(unused_mut)]
        let mut record = task.record.read().await.clone();
        #[cfg(feature = "test-tools")]
        if let Some(trace) = &task.trace {
            record.extra.insert("testTrace".into(), trace.snapshot());
        }
        Ok(record)
    }

    pub async fn watch_progress(&self, id: Uuid) -> Result<DownloadRecord, String> {
        let task = self.task(id).await?;
        let record = {
            let mut record = task.record.write().await;
            if record.progress_requested {
                return Ok(record.clone());
            }
            record.progress_requested = true;
            record.clone()
        };
        self.persist_records()
            .await
            .map_err(|error| error.to_string())?;
        Ok(record)
    }

    pub async fn set_completion_options(
        &self,
        id: Uuid,
        mut options: crate::model::CompletionOptions,
    ) -> Result<DownloadRecord, String> {
        #[cfg(target_os = "linux")]
        if options.hang_up || options.turn_off_computer {
            let capabilities = crate::platform::capabilities(false).await;
            if options.turn_off_computer && !capabilities.shutdown.available {
                return Err(capabilities.shutdown.reason);
            }
            if options.force_shutdown && !capabilities.force_shutdown.available {
                return Err(capabilities.force_shutdown.reason);
            }
            if options.hang_up {
                if !capabilities.disconnect.available {
                    return Err(capabilities.disconnect.reason);
                }
                if !capabilities
                    .connections
                    .iter()
                    .any(|c| Some(&c.id) == options.connection_id.as_ref())
                {
                    return Err("Choose an active connection to disconnect.".into());
                }
            }
        }
        let task = self.task(id).await?;
        let snapshot = {
            let mut record = task.record.write().await;
            if record.status == DownloadStatus::Completed {
                return Err("This download has already completed.".into());
            }
            options.force_shutdown &= options.turn_off_computer;
            record.completion_options = options;
            record.clone()
        };
        self.persist_records()
            .await
            .map_err(|error| error.to_string())?;
        self.emit_record(&snapshot);
        Ok(snapshot)
    }

    pub async fn reveal(&self, id: Uuid) -> Result<(), String> {
        let task = self.task(id).await?;
        let destination = task.record.read().await.destination.clone();
        crate::platform::reveal(Path::new(&destination))
    }

    fn spawn(self: &Arc<Self>, task: Arc<DownloadTask>) {
        if task
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let manager = self.clone();
        let cancel = task.fresh_cancel_token();
        tauri::async_runtime::spawn(async move {
            let result = manager.run(task.clone(), cancel).await;
            if let Err(error) = result {
                manager.handle_run_error(&task, error).await;
                #[cfg(feature = "test-tools")]
                manager.save_test_trace(&task).await;
            }
            if manager.persist_records().await.is_ok() {
                let record = task.record.read().await;
                manager.observe_quality(&task, &record);
            }
            // Shutdown/removal wait for terminal accounting as well as writers.
            task.running.store(false, Ordering::Release);
            manager.dispatch_wake.notify_one();
        });
    }

    #[cfg(feature = "test-tools")]
    async fn save_test_trace(&self, task: &Arc<DownloadTask>) {
        if let Some(trace) = &task.trace {
            let trace = trace.clone();
            let root = self.data_dir.clone();
            let record = task.record.read().await;
            let (id, status) = (record.id, record.status.clone());
            let health = task.health.snapshot(record.torrent.is_some());
            let quality = self.analytics.quality.preview();
            let health_root = root.clone();
            drop(record);
            let _ = tokio::task::spawn_blocking(move || {
                let bytes = serde_json::to_vec(&health).map_err(std::io::Error::other)?;
                crate::platform::write_private_atomic(
                    &health_root.join(format!("dev-health-{id}.json")),
                    &bytes,
                )?;
                let bytes = serde_json::to_vec(&quality).map_err(std::io::Error::other)?;
                crate::platform::write_private_atomic(&health_root.join("dev-quality.json"), &bytes)
            })
            .await;
            if !matches!(
                tokio::task::spawn_blocking(move || trace.save(&root, id, status)).await,
                Ok(Ok(()))
            ) {
                eprintln!("Isolated developer trace could not be saved");
            }
        }
    }

    fn start_scheduler(self: &Arc<Self>) {
        let breadcrumbs = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut timer = interval(Duration::from_secs(30));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                timer.tick().await;
                let _update = breadcrumbs.settings_update_lock.lock().await;
                if !breadcrumbs.settings.read().await.local_crash_history {
                    continue;
                }
                let now = Utc::now().timestamp();
                let mut selected = Vec::new();
                let tasks = breadcrumbs
                    .tasks
                    .read()
                    .await
                    .values()
                    .filter(|task| task.health.observed_from_accept())
                    .cloned()
                    .collect::<Vec<_>>();
                for task in tasks {
                    let record = task.record.read().await;
                    let running = task.running.load(Ordering::Acquire);
                    let saved_at = if running {
                        now
                    } else {
                        record.finished_at.map(|t| t.timestamp()).unwrap_or(0)
                    };
                    if saved_at > now - 7 * 86400 {
                        selected.push((
                            record.created_at,
                            record.id,
                            task.clone(),
                            saved_at,
                            record.torrent.is_some(),
                        ));
                    }
                }
                selected.sort_by_key(|c| std::cmp::Reverse(c.0));
                selected.truncate(20);
                let mut selected = selected
                    .into_iter()
                    .map(|(_, id, task, saved_at, torrent)| {
                        (id, task.health.snapshot(torrent), saved_at)
                    })
                    .collect::<Vec<_>>();
                selected.extend(
                    breadcrumbs
                        .operation_health
                        .cases()
                        .into_iter()
                        .filter(|case| case.saved_at > now - 7 * 86400 && case.saved_at <= now)
                        .map(|case| (case.id, case.report, case.saved_at)),
                );
                let root = breadcrumbs.data_dir.clone();
                let result = tokio::task::spawn_blocking(
                    move || -> Result<(), crate::health_history::SaveError> {
                        let mut cases = crate::health_history::load(&root, now)
                            .map_err(|_| crate::health_history::SaveError::Read)?;
                        for (id, report, saved_at) in selected {
                            cases.retain(|case| case.id != id);
                            cases.push(crate::health_history::Case {
                                id,
                                saved_at,
                                report,
                            });
                        }
                        cases.sort_by_key(|c| std::cmp::Reverse(c.saved_at));
                        cases.truncate(20);
                        crate::health_history::save(&root, &cases)
                            .map_err(|_| crate::health_history::SaveError::Save)
                    },
                )
                .await;
                let mut status = breadcrumbs.history_save_status.lock().unwrap();
                match result {
                    Ok(Ok(())) => status.saved(Utc::now().timestamp()),
                    Ok(Err(error)) => status.failed(error),
                    Err(_) => status.failed(crate::health_history::SaveError::Worker),
                }
            }
        });
        let progress = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut ticker = interval(Duration::from_millis(200));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                let mut events = progress.dirty_progress.lock().unwrap();
                let updates = std::mem::take(&mut events.dirty)
                    .into_values()
                    .collect::<Vec<_>>();
                if !updates.is_empty() {
                    let _ = progress.app.emit("fetchrail://downloads-progress", updates);
                }
            }
        });
        let telemetry = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut ticker = interval(Duration::from_millis(400));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                if let Err(error) = telemetry.poll_torrents().await {
                    eprintln!("Torrent telemetry: {error}");
                }
            }
        });
        let manager = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut ticker = interval(Duration::from_secs(10));
            loop {
                ticker.tick().await;
                if manager.closing.load(Ordering::Acquire) {
                    break;
                }
                manager.reconcile_settings().await;
            }
        });
        let manager = self.clone();
        tauri::async_runtime::spawn(async move {
            // The tick still catches schedules, retries and queue windows.
            let mut ticker = interval(Duration::from_millis(400));
            loop {
                tokio::select! {
                    _ = ticker.tick() => {}
                    _ = manager.dispatch_wake.notified() => {}
                }
                manager.dispatch_ready_downloads().await;
            }
        });
    }

    async fn dispatch_ready_downloads(self: &Arc<Self>) {
        if self.closing.load(Ordering::Acquire)
            || self.dispatch_suspended.load(Ordering::Acquire)
            || self.performance.running()
            || self.diagnostics.active()
        {
            return;
        }
        let _dispatch = self.dispatch_lock.lock().await;
        if self.closing.load(Ordering::Acquire)
            || self.dispatch_suspended.load(Ordering::Acquire)
            || self.performance.running()
            || self.diagnostics.active()
        {
            return;
        }
        let settings = self.settings.read().await.clone();
        let max_concurrent = settings.max_concurrent_downloads;
        let calibrated_volume = if settings.performance_auto {
            let hardware = self
                .performance
                .hardware_async(Path::new(&settings.default_download_dir))
                .await;
            self.performance
                .profile(&hardware)
                .filter(|p| p.simultaneous_downloads < max_concurrent)
                .map(|p| (hardware.drive_key, p.simultaneous_downloads.max(1)))
        } else {
            None
        };
        let tasks = self
            .tasks
            .read()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut running = 0;
        let mut seeds = 0;
        let mut calibrated_running = 0;
        let mut busy = 0usize;
        let max_seeds = self.settings.read().await.torrent.max_seeds;
        for task in &tasks {
            if task.running.load(Ordering::Acquire) {
                busy += 1;
                if task
                    .record
                    .read()
                    .await
                    .torrent
                    .as_ref()
                    .is_some_and(|t| t.selected_ready)
                {
                    if seeds >= max_seeds {
                        let mut record = task.record.write().await;
                        if self
                            .torrent_engine
                            .call(json!({"op":"pause", "id":record.id}))
                            .await
                            .is_ok()
                        {
                            task.running.store(false, Ordering::Release);
                            record.status = DownloadStatus::Queued;
                            record.speed_bps = 0;
                            record.torrent.as_mut().unwrap().upload_speed_bps = 0;
                            self.emit_record(&record);
                        }
                    } else {
                        seeds += 1;
                    }
                } else if record_uses_transfer_slot(&*task.record.read().await) {
                    running += 1;
                }
            }
        }
        for task in &tasks {
            if task.running.load(Ordering::Acquire) {
                if let Some((drive, _)) = &calibrated_volume {
                    let record = task.record.read().await;
                    if !record.torrent.as_ref().is_some_and(|t| t.selected_ready)
                        && crate::performance_platform::volume_key(
                            Path::new(&record.destination)
                                .parent()
                                .unwrap_or(Path::new(&settings.default_download_dir)),
                        )
                        .as_ref()
                            == Some(drive)
                    {
                        calibrated_running += 1;
                    }
                }
            }
            if let Some(policy) = task
                .performance
                .lock()
                .expect("task performance poisoned")
                .as_ref()
            {
                policy.set_eligible(busy <= 1 && seeds == 0);
            }
        }
        let now = Utc::now();
        let paused_queues = self
            .queues
            .read()
            .await
            .iter()
            .filter(|queue| !queue.allows_downloads(now))
            .map(|queue| queue.name.clone())
            .collect::<Vec<_>>();
        // Stop active network work at the end of a queue window; keep pending work queued.
        for task in &tasks {
            let mut record = task.record.write().await;
            if task.running.load(Ordering::Acquire)
                && paused_queues.contains(&record.queue)
                && (record.torrent.is_some()
                    || matches!(
                        record.status,
                        DownloadStatus::Connecting | DownloadStatus::Downloading
                    ))
            {
                if record.torrent.is_some() {
                    let _ = self
                        .torrent_engine
                        .call(json!({"op":"pause", "id":record.id}))
                        .await;
                    task.running.store(false, Ordering::Release);
                }
                record.status = DownloadStatus::Queued;
                record.speed_bps = 0;
                record.eta_seconds = None;
                task.cancel();
                self.emit_record(&record);
            }
        }
        let mut candidates = Vec::new();
        for task in tasks {
            if task.running.load(Ordering::Acquire)
                || task.paused.load(Ordering::Acquire)
                || task.cancelled.load(Ordering::Acquire)
            {
                continue;
            }
            let record = task.record.read().await;
            if !record_is_dispatch_ready(&record, &paused_queues, now) {
                continue;
            }
            candidates.push((
                queue_priority_score(&record, now),
                record.created_at,
                task.clone(),
            ));
        }
        // Urgent items go first, but waiting jobs gain one priority level per
        // hour (up to Urgent), so a steady stream of new urgent downloads
        // cannot starve an older lower-priority download indefinitely.
        candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        #[cfg(feature = "test-tools")]
        if !candidates.is_empty() {
            if let Ok(Some(root)) = crate::platform::test_root() {
                let hold = root.join("hold-admission");
                if hold.exists() {
                    let _ = fs::write(root.join("admission-selected"), b"selected").await;
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while hold.exists() && Instant::now() < deadline {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            }
        }

        for (_, _, task) in candidates {
            let is_seed = task
                .record
                .read()
                .await
                .torrent
                .as_ref()
                .is_some_and(|t| t.selected_ready);
            if is_seed && seeds >= max_seeds {
                continue;
            }
            if !is_seed
                && (running >= max_concurrent
                    || busy.saturating_sub(seeds) >= max_concurrent.saturating_add(1))
            {
                continue;
            }
            let uses_calibrated_drive = if is_seed {
                false
            } else if let Some((drive, _)) = &calibrated_volume {
                let record = task.record.read().await;
                crate::performance_platform::volume_key(
                    Path::new(&record.destination)
                        .parent()
                        .unwrap_or(Path::new(&settings.default_download_dir)),
                )
                .as_ref()
                    == Some(drive)
            } else {
                false
            };
            if uses_calibrated_drive
                && calibrated_volume
                    .as_ref()
                    .is_some_and(|(_, limit)| calibrated_running >= *limit)
            {
                continue;
            }
            {
                let mut record = task.record.write().await;
                if record.status == DownloadStatus::Scheduled {
                    record.status = DownloadStatus::Queued;
                    self.emit_record(&record);
                }
            }
            let record = task.record.read().await.clone();
            task.record.write().await.status = if is_seed {
                DownloadStatus::Seeding
            } else {
                DownloadStatus::Connecting
            };
            // Set both engines' positive allocations before network work begins.
            if let Err(error) = self.apply_torrent_budget().await {
                let mut record = task.record.write().await;
                record.status = DownloadStatus::Failed;
                record.error = Some(error);
                self.emit_record(&record);
                continue;
            }
            if record.torrent.is_some() {
                match self
                    .torrent_engine
                    .call(json!({"op":"resume", "id":record.id}))
                    .await
                {
                    Ok(_) => {
                        task.running.store(true, Ordering::Release);
                        task.record.write().await.status = if is_seed {
                            DownloadStatus::Seeding
                        } else {
                            DownloadStatus::Connecting
                        };
                    }
                    Err(error) => {
                        let mut r = task.record.write().await;
                        r.status = DownloadStatus::Failed;
                        r.error = Some(error);
                        self.emit_record(&r);
                    }
                }
            } else {
                self.spawn(task);
            }
            if is_seed {
                seeds += 1;
            } else {
                running += 1;
                if uses_calibrated_drive {
                    calibrated_running += 1;
                }
            }
            busy += 1;
        }
        let _ = self.apply_torrent_budget().await;
    }

    async fn run(
        self: &Arc<Self>,
        task: Arc<DownloadTask>,
        cancel: CancellationToken,
    ) -> EngineResult<()> {
        let run_started = Instant::now();
        // Own the captured body through preparation. Any early return drops
        // it, and cancellation no longer races a second read of this slot.
        let captured = task.prefetched.lock().unwrap().take();
        task.check_stopped(&cancel)?;
        {
            let mut record = task.record.read().await.clone();
            let part_dir = self.part_dir(&task, record.id);
            if let Some(verified_file) =
                recover_verified_publication(&part_dir, &mut record).await?
            {
                let completed = record.clone();
                *task.record.write().await = record;
                self.persist_and_acknowledge_records().await?;
                task.health.completed(completed.downloaded_bytes);
                self.observe_quality(&task, &completed);
                drop(verified_file);
                let _ = fs::remove_dir_all(&part_dir).await;
                crate::staging::remove_leftovers(&part_dir).await;
                self.emit_record(&completed);
                return Ok(());
            }
        }
        self.stage_beside_file(&task, &cancel).await?;
        self.set_status(&task, &cancel, DownloadStatus::Connecting, None)
            .await?;

        let url = {
            let record = task.record.read().await;
            Url::parse(&record.url)?
        };
        #[cfg(feature = "test-tools")]
        if let Some(trace) = &task.trace {
            trace.phase(trace::Phase::Probe);
        }
        // Transport-only diagnostics time fresh range requests and never write,
        // so they keep no first stream, whose range would go to disk.
        let transport_only = transport_only_diagnostics();
        let verified = task.browser_verification.lock().unwrap().clone();
        // Held locally until the transfer starts, so an early exit releases its permits.
        let mut first_stream = captured.filter(|_| !transport_only && verified.is_some());
        task.check_stopped(&cancel)?;
        let probe = if remote_transport::is_remote_url(&url) {
            let expected_sha256 = task.record.read().await.expected_sha256.clone();
            let info = tokio::select! {
                result = remote_transport::probe(&url, &cancel, expected_sha256.is_some()) => result,
                _ = cancel.cancelled() => return Err(EngineError::Cancelled),
            }
            .map_err(EngineError::Message)?;
            // FTP timestamps and SFTP file attributes are advisory, not strong
            // resource validators. Only a trusted end-to-end hash allows us to
            // reuse saved ranges; the final merge always verifies that hash.
            let validated_resume =
                info.supports_resume && info.total_bytes.is_some() && expected_sha256.is_some();
            ProbeResult {
                total_bytes: info.total_bytes,
                accepts_ranges: validated_resume,
                suggested_file_name: None,
                validator: if validated_resume {
                    expected_sha256.map(|hash| Validator(format!("\"sha256:{hash}\"")))
                } else {
                    None
                },
                final_url: Some(url.clone()),
            }
        } else if let (Some(verified), Some(primary)) = (verified.clone(), first_stream.as_ref()) {
            browser_ranges::plan(verified, primary)
        } else {
            // A fresh start streams its probe response; saved parts need only metadata.
            // So do mirrors: a held first stream keeps the origin permit that a
            // same-origin mirror check needs, which starves it at one request per site.
            let mirrored = !task.mirror_urls.lock().unwrap().is_empty();
            let fresh = !transport_only
                && !mirrored
                && !fs::try_exists(
                    self.part_dir(&task, task.record.read().await.id)
                        .join("transfer.json"),
                )
                .await
                .unwrap_or(false);
            let (probe, primary) = transfer_span!(
                task.trace.as_deref(),
                Probe,
                tokio::select! {
                    result = async {
                        if fresh {
                            Self::first_or_head(&self.client, &url, task.request_context.clone(), task.health.clone()).await
                        } else {
                            Self::first_response(&self.client, &url, task.request_context.as_ref(), Some(&task.health), false).await
                        }
                    } => result,
                    _ = cancel.cancelled() => Err(EngineError::Cancelled),
                }
            )?;
            if verified.is_some_and(|verified| !browser_ranges::same_file(&verified, &probe)) {
                return Err(EngineError::Message(
                    "The server now returns a different file than the browser handed over. Finish it in the browser.".into(),
                ));
            }
            // Transport-only diagnostics never write, so they keep no stream, not even
            // a 200 that ignored the metadata range.
            first_stream = primary.filter(|_| !transport_only);
            probe
        };

        if let Some(size) = task
            .record
            .read()
            .await
            .extra
            .get("metalinkSize")
            .and_then(|value| value.as_u64())
        {
            if probe.total_bytes != Some(size) {
                return Err(EngineError::Message(
                    "The source size differs from the Metalink manifest; no bytes were combined."
                        .into(),
                ));
            }
        }

        // Qualify each alternative against its own HTTP representation
        // validator, range support and the primary length. Cross-origin ETags
        // alone never authorize mixing: add_inner required a trusted SHA-256.
        self.qualify_mirror_sources(&task, &url, &probe, &cancel)
            .await?;

        let settings = self.settings.read().await.clone();
        let snapshot = task.record.read().await.clone();
        let initial_downloaded = snapshot.downloaded_bytes;
        if snapshot
            .extra
            .get("trustedSourceReusePending")
            .and_then(|v| v.as_bool())
            == Some(true)
        {
            // Rebind only checkpointed bytes verified against the local staged
            // content. Mismatched size, missing range support, or an invalid
            // checkpoint leaves the old attempt quarantined by prepare_parts.
            let part_dir = self.part_dir(&task, snapshot.id);
            let recovered =
                rebind_trusted_source_parts(&part_dir, &probe, snapshot.expected_sha256.as_deref())
                    .await?;
            let mut record = task.record.write().await;
            record.extra.remove("trustedSourceReusePending");
            if recovered.is_none() {
                record.downloaded_bytes = 0;
                record.segments.clear();
            } else {
                record.downloaded_bytes = recovered.unwrap_or(0);
            }
            drop(record);
            self.persist_records().await?;
        }
        let (requested_connections, connection_count) = plan::plan_connections(
            &probe,
            snapshot.requested_connections,
            snapshot.connections,
            settings.min_segment_size_mb * 1024 * 1024,
        );

        {
            // Filename changes and torrent storage claims share admission order.
            // Shutdown can cancel this wait while holding the dispatch lock.
            let _dispatch = tokio::select! {
                guard = self.dispatch_lock.lock() => guard,
                _ = cancel.cancelled() => return Err(EngineError::Cancelled),
            };
            let mut record = task.record.write().await;
            task.check_stopped(&cancel)?;
            record.total_bytes = probe.total_bytes;
            record.resume_supported = Some(probe.accepts_ranges);
            record.connections = connection_count;
            record.requested_connections = Some(requested_connections);
            if let Some(name) = &probe.suggested_file_name {
                if record.downloaded_bytes == 0 && !name.is_empty() && !record.name_locked {
                    let name = safe_file_name(name);
                    let current_path = PathBuf::from(&record.destination);
                    if let Some(parent) = current_path.parent() {
                        // A file still in its category's folder follows its real name to the right one.
                        let sorted = settings.folder_for(&name);
                        let parent = if parent == settings.folder_for(&record.file_name)
                            && fs::create_dir_all(&sorted).await.is_ok()
                        {
                            sorted.as_path()
                        } else {
                            parent
                        };
                        let candidate = unique_destination(parent, &name).await;
                        self.check_torrent_path(&candidate)
                            .await
                            .map_err(EngineError::Message)?;
                        record.file_name = candidate
                            .file_name()
                            .and_then(|value| value.to_str())
                            .unwrap_or(&record.file_name)
                            .to_owned();
                        record.destination = candidate.to_string_lossy().to_string();
                    }
                }
            }
            record.status = if task.paused.load(Ordering::Acquire) {
                DownloadStatus::Paused
            } else {
                DownloadStatus::Downloading
            };
            record.error = None;
        }
        let post_probe_persist = tokio::spawn({
            let manager = self.clone();
            async move {
                let _ = manager.persist_records().await;
            }
        });
        #[cfg(windows)]
        if settings.windows_attachment_check {
            tokio::task::spawn_blocking(crate::platform::warm_attachment_worker);
        }

        task.check_stopped(&cancel)?;
        // A server name can sort the file into another folder, perhaps on
        // another drive, before any byte is staged.
        self.stage_beside_file(&task, &cancel).await?;

        let total = probe.total_bytes;
        self.emit_record(&*task.record.read().await);
        let part_dir = self.part_dir(&task, task.record.read().await.id);
        #[cfg(feature = "test-tools")]
        let test_range_plan = if crate::platform::test_root()
            .map_err(EngineError::Message)?
            .is_some()
        {
            std::env::var("FETCHRAIL_TEST_RANGE_PLAN").ok()
        } else {
            None
        };
        #[cfg(not(feature = "test-tools"))]
        let test_range_plan: Option<String> = None;

        // A tuning change must never repartition or erase an existing resumable transfer.
        let saved_manifest = if probe.total_bytes.is_some() && probe.validator.is_some() {
            fs::read(part_dir.join("transfer.json"))
                .await
                .ok()
                .and_then(|bytes| serde_json::from_slice::<PartManifest>(&bytes).ok())
        } else {
            None
        };
        let mut ranges = plan::plan_ranges(
            &probe,
            remote_transport::is_remote_url(&url),
            connection_count,
            settings.min_segment_size_mb * 1024 * 1024,
            test_range_plan.as_deref(),
            saved_manifest.as_ref(),
        );
        let destination = PathBuf::from(task.record.read().await.destination.clone());
        let hardware = if settings.performance_auto
            && !snapshot.connections_manual
            && !remote_transport::is_remote_url(&url)
        {
            Some(
                self.performance
                    .hardware_async(
                        destination
                            .parent()
                            .unwrap_or(Path::new(&settings.default_download_dir)),
                    )
                    .await,
            )
        } else {
            None
        };
        let completion_policy = crate::performance::CompletionPolicy {
            attachment_check: cfg!(windows) && settings.windows_attachment_check,
            expected_sha256: snapshot.expected_sha256.is_some(),
            staging_volume_key: crate::performance_platform::volume_key(&part_dir)
                .unwrap_or_default(),
        };
        let policy = hardware
            .as_ref()
            .filter(|_| probe.accepts_ranges && probe.validator.is_some() && ranges.len() > 1)
            .map(|h| {
                let ceiling = ranges.len().min(requested_connections).max(1).min(
                    if h.available_memory_bytes
                        .is_some_and(|v| v < 256 * 1024 * 1024)
                    {
                        2
                    } else {
                        32
                    },
                );
                let start = self.performance.connections_with_policy(
                    &url.origin().ascii_serialization(),
                    h,
                    total.unwrap_or(0),
                    ceiling,
                    &completion_policy,
                );
                let profile = self.performance.profile(h);
                let buffer = profile
                    .as_ref()
                    .map_or(TRANSFER_BUFFER_SIZE, |p| p.buffer_bytes);
                let buffer = if h
                    .available_memory_bytes
                    .is_some_and(|v| v < 256 * 1024 * 1024)
                {
                    64 * 1024
                } else {
                    buffer
                };
                let policy = crate::performance::LivePolicy::new(start, ceiling, buffer);
                if let Some(profile) = profile {
                    policy
                        .capacity_hint_bps
                        .store(profile.measured_network_bps, Ordering::Relaxed);
                }
                policy
            });
        *task.performance.lock().expect("task performance poisoned") = policy.clone();
        task.health.policy(crate::health::EffectivePolicy {
            connections: policy
                .as_ref()
                .map_or(requested_connections, |p| p.target.load(Ordering::Relaxed)),
            pools: 0,
            ranges: ranges.len(),
            max_requests_per_origin: settings.max_requests_per_origin,
            minimum_range_bytes: settings.min_segment_size_mb * 1024 * 1024,
            file_limit_bps: snapshot.speed_limit_bps,
            global_limit_bps: settings.speed_limit_bps,
            automatic: policy.is_some(),
            attachment_check: cfg!(windows) && settings.windows_attachment_check,
            expected_hash: snapshot.expected_sha256.is_some(),
        });

        prepare_parts(&part_dir, &probe, &ranges).await?;

        let segments = Arc::new(Mutex::new(segment_counters(&part_dir, &ranges).await?));
        self.update_progress_record(
            &task,
            segment_progress(&current_segments(&segments), &[]),
            total,
            0,
            0,
            0,
        )
        .await;
        let progress_stop = CancellationToken::new();
        let progress_handle = self.spawn_progress_reporter(
            task.clone(),
            segments.clone(),
            progress_stop.clone(),
            total,
        );

        *task.prefetched.lock().unwrap() = first_stream.filter(|_| {
            current_segments(&segments)
                .first()
                .is_some_and(|first| first.downloaded.load(Ordering::Relaxed) == 0)
        });
        let mut exclusive_stage = if cfg!(windows)
            && shared_staging(&part_dir).await.unwrap_or(false)
            && initial_downloaded == 0
            && total.is_some()
            && snapshot.expected_sha256.is_none()
            && !remote_transport::is_remote_url(&url)
            && probe.accepts_ranges
            && probe.validator.is_some()
        {
            open_exclusive_shared_stage(&part_dir.join("0.part"))
        } else {
            None
        };
        let transfer_result = async {
            let first_result = if remote_transport::is_remote_url(&url) {
                remote_download::download_ranges(
                    &self.limiter,
                    &task,
                    &cancel,
                    &url,
                    &part_dir,
                    &current_segments(&segments),
                    &probe,
                )
                .await
            } else {
                Self::download_ranges_with_pools(
                    &self.client,
                    &self.limiter,
                    &task,
                    &cancel,
                    &url,
                    &part_dir,
                    &current_segments(&segments),
                    &probe,
                    Some(&self.client_pools),
                    exclusive_stage.as_ref(),
                )
                .await
            };

            if matches!(first_result, Err(EngineError::RangeUnsupported)) {
                exclusive_stage = None;
                task.qualified_mirrors.lock().unwrap().clear();
                task.health.cause(crate::health::Cause::RangeIgnored);
                {
                    let mut record = task.record.write().await;
                    record.connections = 1;
                    record.resume_supported = Some(false);
                    record.downloaded_bytes = 0;
                }
                ranges = match total {
                    Some(total) => split_ranges(total, 1),
                    None => vec![ByteRange {
                        start: 0,
                        end: u64::MAX,
                    }],
                };
                let fallback = ProbeResult {
                    accepts_ranges: false,
                    ..probe.clone()
                };
                // An untouched first response still starts at byte 0 and serves the fallback.
                drop(
                    task.prefetched
                        .lock()
                        .unwrap()
                        .take_if(|primary| primary.offset != 0),
                );
                prepare_parts(&part_dir, &fallback, &ranges).await?;
                let single = segment_counters(&part_dir, &ranges).await?;
                *segments.lock().expect("segments mutex poisoned") = single.clone();
                if remote_transport::is_remote_url(&url) {
                    remote_download::download_ranges(
                        &self.limiter,
                        &task,
                        &cancel,
                        &url,
                        &part_dir,
                        &single,
                        &fallback,
                    )
                    .await?;
                } else {
                    Self::download_ranges_with_pools(
                        &self.client,
                        &self.limiter,
                        &task,
                        &cancel,
                        &url,
                        &part_dir,
                        &single,
                        &fallback,
                        Some(&self.client_pools),
                        None,
                    )
                    .await?;
                }
            } else {
                first_result?;
            }
            Ok::<(), EngineError>(())
        }
        .await;
        // A first stream left mid-file cannot serve a later run; release its permits.
        drop(task.prefetched.lock().unwrap().take());

        progress_stop.cancel();
        let _ = progress_handle.await;
        task.record
            .write()
            .await
            .extra
            .insert("tailUncommittedBytes".into(), json!(0));
        task.health.sample(false);
        // The reporter's last tick can trail the final bytes; settle the record before leaving.
        let settled = segment_progress(&current_segments(&segments), &[]);
        #[cfg(feature = "test-tools")]
        if let Some(trace) = &task.trace {
            trace.durable_bytes.store(
                current_segments(&segments)
                    .iter()
                    .map(|s| s.durable.load(Ordering::Relaxed))
                    .sum(),
                Ordering::Relaxed,
            );
        }
        let transferred = settled
            .iter()
            .map(|part| part.downloaded_bytes)
            .sum::<u64>();
        // Every writer and the reporter have drained, including on failure or cancellation.
        // Settle logical health separately from the later verified, durable completion.
        task.health.transfer_progress(transferred, total, 0);
        self.update_progress_record(&task, settled, total, 0, 0, 0)
            .await;
        transfer_result?;
        task.check_stopped(&cancel)?;

        self.set_status(&task, &cancel, DownloadStatus::Merging, None)
            .await?;
        let (destination, verified_file) = self
            .merge_parts(&task, &cancel, &part_dir, &ranges, exclusive_stage)
            .await?;
        let final_bytes = total.unwrap_or(transferred);
        let snapshot = {
            let mut record = task.record.write().await;
            record.destination = destination.to_string_lossy().to_string();
            record.file_name = destination
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or(&record.file_name)
                .to_owned();
            record.downloaded_bytes = final_bytes;
            record.segments.clear();
            record.speed_bps = 0;
            record.eta_seconds = Some(0);
            record.status = DownloadStatus::Completed;
            record.error = None;
            record.extra.remove("retryAttempts");
            record.extra.remove("nextRetryAt");
            record.extra.remove("failureCategory");
            record.extra.remove("finalizingPhase");
            record.finished_at = Some(Utc::now());
            record.clone()
        };
        let _ = post_probe_persist.await;
        #[cfg(feature = "test-tools")]
        if let Some(trace) = &task.trace {
            trace.phase(trace::Phase::Catalog);
        }
        transfer_span!(
            task.trace.as_deref(),
            Catalog,
            self.persist_and_acknowledge_records().await
        )?;
        #[cfg(feature = "test-tools")]
        if let Some(trace) = &task.trace {
            trace.catalog_acknowledged.store(true, Ordering::Release);
        }
        task.health.completed(final_bytes);
        self.observe_quality(&task, &snapshot);
        drop(verified_file);
        let final_completion_policy = crate::performance::CompletionPolicy {
            attachment_check: task
                .health
                .attachment_check()
                .unwrap_or(completion_policy.attachment_check),
            expected_sha256: snapshot.expected_sha256.is_some(),
            staging_volume_key: crate::performance_platform::volume_key(&part_dir)
                .unwrap_or_default(),
        };
        if initial_downloaded == 0 && final_completion_policy == completion_policy {
            if let (Some(policy), Some(hardware)) = (policy, hardware) {
                let (connections, bps) = policy.best();
                if !policy.contaminated.load(Ordering::Relaxed)
                    && self.limiter.quantum() == usize::MAX
                    && task.limiter.quantum() == usize::MAX
                {
                    self.performance.learn_with_policy(
                        &url.origin().ascii_serialization(),
                        &hardware,
                        final_bytes,
                        connections,
                        bps,
                        run_started.elapsed(),
                        &completion_policy,
                    );
                }
            }
        }
        let _ = fs::remove_dir_all(&part_dir).await;
        crate::staging::remove_leftovers(&part_dir).await;
        #[cfg(feature = "test-tools")]
        self.save_test_trace(&task).await;
        self.emit_record(&snapshot);
        if snapshot.file_name.to_ascii_lowercase().ends_with(".zip") {
            crate::archive::notify_completion();
        }
        crate::download_window::on_completion(&self.app, &snapshot).await;
        Ok(())
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    async fn download_ranges(
        client: &Client,
        limiter: &RateLimiter,
        task: &Arc<DownloadTask>,
        cancel: &CancellationToken,
        url: &Url,
        part_dir: &Path,
        segments: &[SegmentCounter],
        probe: &ProbeResult,
    ) -> EngineResult<()> {
        Self::download_ranges_with_pools(
            client, limiter, task, cancel, url, part_dir, segments, probe, None, None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_ranges_with_pools(
        client: &Client,
        limiter: &RateLimiter,
        task: &Arc<DownloadTask>,
        cancel: &CancellationToken,
        url: &Url,
        part_dir: &Path,
        segments: &[SegmentCounter],
        probe: &ProbeResult,
        pool_source: Option<&Mutex<Vec<Client>>>,
        exclusive_stage: Option<&Arc<std::fs::File>>,
    ) -> EngineResult<()> {
        task.check_stopped(cancel)?;
        let batch_cancel = cancel.child_token();
        task.record.write().await.extra.remove("slowSourceRetained");
        *task.received_sha256.lock().expect("received hash poisoned") = None;
        let peer_rate = AtomicU64::new(0);
        let live_peer_rate = AtomicU64::new(0);
        let shared = shared_staging(part_dir).await?;
        let coalescer = shared.then(|| Arc::new(writer::SyncCoalescer::default()));
        #[cfg(feature = "test-tools")]
        if let Some(trace) = &task.trace {
            trace.phase(trace::Phase::Body);
        }
        let next_range = AtomicUsize::new(0);
        let mirror_pool = task.qualified_mirrors.lock().unwrap().clone();
        let mirror_pool = &mirror_pool;
        let record = task.record.read().await;
        let workers = record
            .requested_connections
            .unwrap_or(record.connections)
            .clamp(1, 32)
            .min(segments.len());
        drop(record);
        let pool_count = if probe.accepts_ranges && probe.validator.is_some() {
            transfer_pool_count(probe.total_bytes.unwrap_or(0), workers)
        } else {
            1
        };
        #[cfg(feature = "test-tools")]
        let pool_count = if crate::platform::test_root().is_ok_and(|root| root.is_some()) {
            match std::env::var("FETCHRAIL_TEST_HTTP_POOLS").as_deref() {
                Ok("1") => 1,
                Ok("4") => workers.min(4),
                _ => pool_count,
            }
        } else {
            pool_count
        };
        task.health
            .range_layout(workers, pool_count, segments.len());
        let clients = if let Some(pool_source) = pool_source {
            let mut pools = pool_source.lock().unwrap_or_else(|e| e.into_inner());
            while pools.len() < pool_count {
                pools.push(download_client_builder().build()?);
            }
            pools[..pool_count].to_vec()
        } else {
            // Preserve the caller's client (including custom TLS roots/proxies in tests).
            vec![client.clone()]
        };
        let clients_ref = &clients;
        let coalescer_ref = coalescer.as_ref();
        let exclusive_ref = exclusive_stage.filter(|_| shared);
        let next_pool_index = AtomicUsize::new(clients.len());
        // Each original worker owns one slot until its canonical queue is
        // exhausted. Tail helpers can reserve only slots already released.
        let worker_slots = Arc::new(tokio::sync::Semaphore::new(workers));
        let (has_primary, proven) = {
            let primary = task.prefetched.lock().unwrap();
            (primary.is_some(), primary.as_ref().is_none_or(|p| p.proven))
        };
        let growth = grow::Growth::new(proven, &batch_cancel);
        let policy = task.performance.lock().unwrap().clone();
        // Account for the retained stream before any peers can use up the target.
        let mut primary_permit = match policy.as_ref().filter(|_| has_primary) {
            Some(policy) => Some(
                policy
                    .acquire(&batch_cancel)
                    .await
                    .ok_or(EngineError::Cancelled)?,
            ),
            None => None,
        };
        // Ranges that exhausted their attempts while others are healthy, and how
        // often each went back on the queue.
        let requeued = Mutex::new(std::collections::VecDeque::<usize>::new());
        let requeues = (0..segments.len())
            .map(|_| std::sync::atomic::AtomicU8::new(0))
            .collect::<Vec<_>>();
        let completed = AtomicUsize::new(0);
        // Failed attempts across all ranges: when every range fails, the source does.
        let failures = AtomicUsize::new(0);
        let other_bytes = |index: usize| {
            segments
                .iter()
                .enumerate()
                .filter(|&(other, _)| other != index)
                .map(|(_, segment)| segment.downloaded.load(Ordering::Relaxed))
                .sum::<u64>()
        };
        let futures = (0..workers).map(|worker_index| {
            let policy = policy.clone();
            let mut range_permit = if worker_index == 0 { primary_permit.take() } else { None };
            let worker_client = clients[worker_index % clients.len()].clone();
            let mut pool_index = worker_index % clients.len();
            let batch_cancel = &batch_cancel;
            let peer_rate = &peer_rate;
            let live_peer_rate = &live_peer_rate;
            let next_range = &next_range;
            let next_pool_index = &next_pool_index;
            let worker_slots = worker_slots.clone();
            let growth = &growth;
            let (requeued, requeues, completed, failures, other_bytes) =
                (&requeued, &requeues, &completed, &failures, &other_bytes);
            async move {
                let _worker_slot = tokio::select! {
                    permit = worker_slots.clone().acquire_owned() => permit.map_err(|_| EngineError::Cancelled)?,
                    _ = batch_cancel.cancelled() => return Err(EngineError::Cancelled),
                };
                let mut client = worker_client;
                let mut forced = None;
                let mut gave_up = false;
                loop {
                    task.check_stopped(batch_cancel)?;
                    let fresh = || {
                        Some(next_range.fetch_add(1, Ordering::Relaxed))
                            .filter(|&index| index < segments.len())
                    };
                    let retry = || requeued.lock().unwrap().pop_front();
                    let continuing_alone = forced.is_some() && growth.refused();
                    let index = match forced.take() {
                        Some(index) => index,
                        // After a refusal the first stream finishes every range in order.
                        None if growth.refused() => return Ok(()),
                        // A worker that just gave up a range tries other work first.
                        None if std::mem::take(&mut gave_up) => match fresh().or_else(retry) {
                            Some(index) => index,
                            None => return Ok(()),
                        },
                        None => match retry().or_else(fresh) {
                            Some(index) => index,
                            None => return Ok(()),
                        },
                    };
                    let segment = &segments[index];
                    let others_before = (other_bytes(index), failures.load(Ordering::Relaxed));
                    let mut own_failures = 0;
                    // This worker continues the run's first response (see `grow`).
                    let primary_turn = continuing_alone || task
                        .prefetched
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|primary| primary.offset == segment.range.start);
                    let unproven_primary = primary_turn && !growth.proven();
                    let handoff = tail::Handoff::new(
                        worker_slots.clone(), next_range, segments.len(),
                        shared && probe.accepts_ranges && probe.validator.is_some() && probe.final_url.is_some(),
                    );
                    // Retry only this range so healthy connections keep their throughput.
                    let result = async {
                        // Range workers stand down unsent when ranges are refused.
                        let batch_cancel = growth.cancel_for(primary_turn, batch_cancel);
                        #[cfg(feature = "test-tools")]
                        let mut previous_retry_cause = None;
                        let mut recovery = PeerRecovery::Peers;
                        let mut before_bps = 0;
                        // Try enough sources to reach every qualified mirror,
                        // still bounded to eight hard attempts per range.
                        // Rate-limit (429/503) cooldowns use a separate budget so
                        // temporary edge throttling doesn't kill a healthy transfer.
                        let budget = RANGE_ATTEMPTS.max(mirror_pool.len()).min(8);
                        let mut attempt = 0usize;
                        let mut hard_attempts = 0usize;
                        let mut rate_limit_attempts = 0usize;
                        loop {
                            #[cfg(feature = "test-tools")]
                            if attempt > 0 {
                                if let Some(trace) = &task.trace {
                                    let remaining = (segment.range.end != u64::MAX).then(|| {
                                        segment.range.len().saturating_sub(
                                            segment.downloaded.load(Ordering::Relaxed),
                                        )
                                    });
                                    trace.retry(
                                        index,
                                        attempt,
                                        previous_retry_cause.unwrap_or(trace::RetryCause::Other),
                                        remaining,
                                    );
                                }
                            }
                            task.check_stopped(batch_cancel)?;
                            // The open first stream never queues behind range workers.
                            if let Some(policy) = policy.as_ref().filter(|_| !primary_turn) {
                                if range_permit.is_none() || policy.should_drain() {
                                    drop(range_permit.take());
                                    segment.waiting.store(true, Ordering::Relaxed);
                                    range_permit = Some(
                                        policy
                                            .acquire(batch_cancel)
                                            .await
                                            .ok_or(EngineError::Cancelled)?,
                                    );
                                    segment.waiting.store(false, Ordering::Relaxed);
                                }
                            }
                            let attempt_at = Instant::now();
                            let before_attempt = segment.downloaded.load(Ordering::Relaxed);
                            let selected = (!mirror_pool.is_empty())
                                .then(|| &mirror_pool[(index + attempt) % mirror_pool.len()]);
                            if let Some(source) = selected {
                                source.attempts.fetch_add(1, Ordering::Relaxed);
                            }
                            let source_url = selected.map_or(url, |source| &source.url);
                            let source_probe = selected.map_or(probe, |source| &source.probe);
                            let rehashed_bytes = AtomicU64::new(0);
                            let result = Self::download_segment(
                                &client,
                                pool_index,
                                limiter,
                                task,
                                batch_cancel,
                                source_url,
                                part_dir,
                                index,
                                segment,
                                source_probe,
                                peer_rate,
                                segments,
                                workers,
                                shared,
                                live_peer_rate,
                                // Until ranges are proven, the first stream is never replaced.
                                if unproven_primary {
                                    PeerRecovery::Disabled
                                } else if source_probe.accepts_ranges && source_probe.validator.is_some() {
                                    if hard_attempts < 2 {
                                        recovery
                                    } else {
                                        PeerRecovery::ObserveOnly(before_bps)
                                    }
                                } else {
                                    PeerRecovery::Disabled
                                },
                                &rehashed_bytes,
                                None,
                                (!unproven_primary).then_some(&handoff),
                                (!primary_turn).then_some(growth),
                                coalescer_ref,
                                exclusive_ref,
                            )
                            .await;
                            // Yielded acknowledges that the original writer and
                            // its checkpoint have drained before helpers start.
                            let yielded = matches!(result, Ok(tail::SegmentEnd::Yielded(_)));
                            let result = match result {
                                Ok(tail::SegmentEnd::Yielded(yielded_hash)) => {
                                    let progressed = segment.downloaded.load(Ordering::Relaxed).saturating_sub(before_attempt);
                                    let yielded_bps = (progressed > 0).then(||
                                        (progressed as f64 / attempt_at.elapsed().as_secs_f64().max(0.001)) as u64);
                                    task.health.attempt(index, attempt, attempt_at, progressed, None);
                                    if attempt > 0 {
                                        task.health.retry_evidence(index, (attempt + 1) as u8, before_bps,
                                            yielded_bps, rehashed_bytes.load(Ordering::Relaxed));
                                    }
                                    drop(range_permit.take());
                                    let skip_pool = pool_index % clients_ref.len();
                                    let helper_pools: Vec<Client> = clients_ref
                                        .iter()
                                        .enumerate()
                                        .filter(|(i, _)| *i != skip_pool)
                                        .map(|(_, c)| c.clone())
                                        .collect();
                                    let cohort = handoff.run(
                                        limiter,
                                        task,
                                        batch_cancel,
                                        source_url,
                                        part_dir,
                                        index,
                                        segment,
                                        source_probe,
                                        next_pool_index,
                                        yielded_hash,
                                        &helper_pools,
                                        coalescer_ref,
                                        exclusive_ref,
                                    ).await;
                                    match cohort {
                                        Ok(()) => return Ok(()),
                                        Err(error) if mirror_pool.len() > 1
                                            && (tail::mirror_failover(&error) || tail::transient(&error)) => {
                                            // Resume on the next already-qualified mirror through
                                            // the ordinary loop and its remaining attempt budget.
                                            // The one-shot handoff cannot start another child wave.
                                            Err(error)
                                        }
                                        Err(error) if tail::transient(&error) && !batch_cancel.is_cancelled() => {
                                            // A failed cohort gets one final ordinary
                                            // response from the promoted prefix; it
                                            // cannot reset the bounded retry loop.
                                            task.health.cause(error.health_cause(task.health.failed_phase()));
                                            task.health.tail_update(|tail| tail.ordinary_fallbacks = tail.ordinary_fallbacks.saturating_add(1));
                                            task.record.write().await.extra.insert("tailOrdinaryFallback".into(), json!(true));
                                            let delay = match &error {
                                                EngineError::RetryAfter { delay, .. } => *delay,
                                                _ => Duration::from_millis(500),
                                            };
                                            tokio::select! {
                                                _ = tokio::time::sleep(delay) => {},
                                                _ = batch_cancel.cancelled() => return Err(EngineError::Cancelled),
                                            }
                                            if let Some(policy) = &policy {
                                                range_permit = Some(policy.acquire(batch_cancel).await.ok_or(EngineError::Cancelled)?);
                                            }
                                            let client = download_client_builder().build()?;
                                            let pool = next_pool_index.fetch_add(1, Ordering::Relaxed);
                                            let fallback_at = Instant::now();
                                            let fallback_before = segment.downloaded.load(Ordering::Relaxed);
                                            let fallback_rehashed = AtomicU64::new(0);
                                            if let Some(source) = selected {
                                                source.attempts.fetch_add(1, Ordering::Relaxed);
                                            }
                                            let result = Self::download_segment(&client, pool, limiter, task, batch_cancel,
                                                source_url, part_dir, index, segment, source_probe, peer_rate, segments, workers,
                                                shared, live_peer_rate, PeerRecovery::ObserveOnly(yielded_bps.unwrap_or(before_bps)),
                                                &fallback_rehashed, None, None, None, coalescer_ref, exclusive_ref).await.map(|_| ());
                                            if result.is_err() {
                                                if let Some(source) = selected {
                                                    source.failures.fetch_add(1, Ordering::Relaxed);
                                                }
                                            }
                                            let progressed = segment.downloaded.load(Ordering::Relaxed).saturating_sub(fallback_before);
                                            let after_bps = (progressed > 0).then(||
                                                (progressed as f64 / fallback_at.elapsed().as_secs_f64().max(0.001)) as u64);
                                            task.health.attempt(index, attempt + 1, fallback_at, progressed,
                                                result.as_ref().err().map(|error| error.health_cause(task.health.failed_phase())));
                                            task.health.retry_evidence(index, (attempt + 2) as u8, yielded_bps.unwrap_or(before_bps),
                                                after_bps, fallback_rehashed.load(Ordering::Relaxed));
                                            return result;
                                        }
                                        Err(error) => return Err(error),
                                    }
                                }
                                other => other.map(|_| ()),
                            };
                            if result.is_err() {
                                if let Some(source) = selected {
                                    source.failures.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            let attempt_bytes = segment.downloaded.load(Ordering::Relaxed).saturating_sub(before_attempt);
                            let after_bps = (attempt_bytes > 0).then(|| {
                                (attempt_bytes as f64 / attempt_at.elapsed().as_secs_f64().max(0.001)) as u64
                            });
                            if attempt > 0 && !yielded {
                                task.health.retry_evidence(
                                    index,
                                    (attempt + 1) as u8,
                                    before_bps,
                                    after_bps,
                                    rehashed_bytes.load(Ordering::Relaxed),
                                );
                            }
                            if !yielded {
                                task.health.attempt(index, attempt, attempt_at,
                                    segment.downloaded.load(Ordering::Relaxed).saturating_sub(before_attempt),
                                    result.as_ref().err().map(|error| error.health_cause(task.health.failed_phase())));
                            }
                            let Err(error) = result else {
                                return Ok(());
                            };
                            let is_short_rate_limit = matches!(
                                &error,
                                EngineError::RetryAfter { status, delay }
                                    if *status == StatusCode::TOO_MANY_REQUESTS
                                        && *delay <= Duration::from_secs(60)
                            );
                            if !is_short_rate_limit {
                                own_failures += 1;
                                failures.fetch_add(1, Ordering::Relaxed);
                            }
                            #[cfg(test)]
                            eprintln!("Range {index}, attempt {attempt}: {:?}", error.health_cause(task.health.failed_phase()));
                            let transient = tail::transient(&error)
                                || (mirror_pool.len() > 1 && tail::mirror_failover(&error));
                            if !transient {
                                return Err(error);
                            }
                            let delay = if is_short_rate_limit {
                                let EngineError::RetryAfter { delay, .. } = &error else {
                                    unreachable!()
                                };
                                if rate_limit_attempts >= MAX_RATE_LIMIT_ATTEMPTS {
                                    return Err(error);
                                }
                                // Release our concurrency slot immediately while cooling down so
                                // stepped-down OriginGate/LivePolicy caps take effect right away.
                                drop(range_permit.take());
                                let floor = Duration::from_millis(
                                    (500u64 << rate_limit_attempts.min(3)).min(4_000),
                                );
                                let jitter_ms =
                                    ((worker_index as u64 * 173 + rate_limit_attempts as u64 * 97) % 750) + 50;
                                rate_limit_attempts += 1;
                                (*delay).max(floor) + Duration::from_millis(jitter_ms)
                            } else if let EngineError::RetryAfter { delay, .. } = &error {
                                if hard_attempts + 1 >= budget {
                                    return Err(error);
                                }
                                drop(range_permit.take());
                                hard_attempts += 1;
                                *delay
                            } else {
                                if hard_attempts + 1 >= budget {
                                    return Err(error);
                                }
                                let backoff = retry_backoff(hard_attempts);
                                hard_attempts += 1;
                                backoff
                            };
                            task.health.cause(error.health_cause(task.health.failed_phase()));
                            #[cfg(feature = "test-tools")]
                            {
                                previous_retry_cause = Some(trace::RetryCause::from_error(&error));
                            }
                            if let EngineError::Slow(previous_rate) = &error {
                                recovery = PeerRecovery::Replacement(*previous_rate);
                                // Other slow ranges still need the healthy peers' reference rate.
                                client = download_client_builder().build()?;
                                pool_index = next_pool_index.fetch_add(1, Ordering::Relaxed);
                            }
                            before_bps = match &error {
                                EngineError::Slow(rate) => *rate,
                                _ => after_bps.unwrap_or(0),
                            };
                            transfer_span!(task.trace.as_deref(),Retry,tokio::select! {
                                _ = tokio::time::sleep(delay) => {},
                                _ = batch_cancel.cancelled() => return Err(EngineError::Cancelled),
                            });
                            // Appending requires a file identity: a single stream with one
                            // continues with a validated range (see download_segment).
                            if probe.validator.is_none() || probe.total_bytes.is_none() {
                                match fs::remove_file(part_dir.join(format!("{index}.part"))).await
                                {
                                    Ok(()) => {}
                                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                                    Err(error) => return Err(error.into()),
                                }
                                segment.downloaded.store(0, Ordering::Relaxed);
                            }
                            attempt = attempt.saturating_add(1);
                        }
                    }
                    .await;
                    let result = match result {
                        // Ranges failed before a 206 proved them; nothing was
                        // written, and the first stream finishes the file alone.
                        Err(_) if !primary_turn
                            && !batch_cancel.is_cancelled()
                            && (growth.refused() || growth.refuse()) => return Ok(()),
                        // Other ranges are completing, or advancing while failing less
                        // often than this one, so the source is healthy: another worker
                        // resumes this range from its saved offset.
                        Err(error) if !batch_cancel.is_cancelled()
                            && !growth.refused()
                            && (completed.load(Ordering::Acquire) > 0
                                || (other_bytes(index) > others_before.0
                                    && failures.load(Ordering::Relaxed).saturating_sub(others_before.1 + own_failures) < own_failures))
                            && (tail::transient(&error)
                                || (mirror_pool.len() > 1 && tail::mirror_failover(&error)))
                            && requeues[index].fetch_add(1, Ordering::AcqRel) < MAX_REQUEUES =>
                        {
                            task.health.cause(error.health_cause(task.health.failed_phase()));
                            requeued.lock().unwrap().push_back(index);
                            gave_up = true;
                            continue;
                        }
                        result => result,
                    };
                    if result.is_err() {
                        batch_cancel.cancel();
                        return result;
                    }
                    if completed.fetch_add(1, Ordering::Release) == 0 {
                        // Reset retryAttempts after real progress so long transfers can recover across
                        // intermittent edge rate-limit waves without hitting the 6-attempt ceiling.
                        if task.record.read().await.extra.contains_key("retryAttempts") {
                            task.record.write().await.extra.remove("retryAttempts");
                        }
                    }
                    let boundary = segment.range.end.saturating_add(1);
                    if primary_turn
                        && task
                            .prefetched
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|primary| primary.offset == boundary)
                    {
                        if policy.as_ref().is_some_and(|policy| policy.target.load(Ordering::Acquire) == 1) {
                            // No peer can prove ranges while this stream owns
                            // the only slot. Continue without a boundary wait.
                            growth.refuse();
                        }
                        forced = growth
                            .continue_after(index, next_range, segments.len(), batch_cancel)
                            .await;
                        if forced.is_none() {
                            // A range worker owns the next range; release this stream.
                            drop(task.prefetched.lock().unwrap().take_if(|primary| primary.offset == boundary));
                        }
                    } else if primary_turn && growth.refused() && index + 1 < segments.len() {
                        // A bounded retry recovered this range after the retained
                        // response disconnected. Its peers already stood down.
                        forced = Some(index + 1);
                    }
                }
            }
        });
        let receiving_rates = async {
            let mut previous = segments
                .iter()
                .map(|s| s.downloaded.load(Ordering::Relaxed))
                .collect::<Vec<_>>();
            let mut previous_rate = 0;
            let mut sampled_at = Instant::now();
            let mut generation = task
                .performance
                .lock()
                .expect("task performance poisoned")
                .as_ref()
                .map(|p| p.generation.load(Ordering::Acquire));
            loop {
                tokio::time::sleep(Duration::from_secs(4)).await;
                let elapsed = sampled_at.elapsed().as_secs_f64();
                let (mut bytes, mut peer_bytes, mut receiving) = (0u64, 0u64, 0usize);
                for (segment, prior) in segments.iter().zip(&mut previous) {
                    let current = segment.downloaded.load(Ordering::Relaxed);
                    let delta = current.saturating_sub(*prior);
                    bytes += delta;
                    if segment.active.load(Ordering::Relaxed) && delta > 0 {
                        peer_bytes += delta;
                        receiving += 1;
                    }
                    *prior = current;
                }
                let rate = if receiving >= 2
                    && limiter.quantum() == usize::MAX
                    && task.limiter.quantum() == usize::MAX
                {
                    (peer_bytes as f64 / elapsed / receiving as f64) as u64
                } else {
                    0
                };
                live_peer_rate.store(rate.min(previous_rate), Ordering::Relaxed);
                if let Some(policy) = task
                    .performance
                    .lock()
                    .expect("task performance poisoned")
                    .as_ref()
                {
                    policy.observe(
                        bytes,
                        Duration::from_secs_f64(elapsed),
                        receiving,
                        limiter.quantum() == usize::MAX
                            && task.limiter.quantum() == usize::MAX
                            && !task.tail_progress.has_active(),
                        generation.unwrap_or(u64::MAX),
                    );
                    generation = Some(policy.generation.load(Ordering::Acquire));
                }
                previous_rate = rate;
                sampled_at = Instant::now();
            }
        };
        let results = tokio::select! { results = join_all(futures) => results, _ = receiving_rates => unreachable!() };
        if growth.refused() {
            // The source refused ranges; the first stream did all the work.
            let mut record = task.record.write().await;
            record.connections = 1;
            record.resume_supported = Some(false);
        }
        let errors = results
            .into_iter()
            .filter_map(Result::err)
            .collect::<Vec<_>>();
        tail::cohort_error(errors).map_or(Ok(()), Err)
    }

    #[cfg(feature = "test-tools")]
    async fn receive_transport_only(
        mut response: reqwest::Response,
        expected: u64,
        trace: &trace::Trace,
        cancel: &CancellationToken,
    ) -> EngineResult<()> {
        trace.transport_only.store(true, Ordering::Relaxed);
        let mut received = 0u64;
        let deadline = tokio::time::sleep(Duration::from_secs(40));
        tokio::pin!(deadline);
        loop {
            let chunk = transfer_span!(
                Some(trace),
                Body,
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(EngineError::Cancelled),
                    _ = &mut deadline => return Err(EngineError::Message("Transport-only diagnostic reached its safety bound.".into())),
                    chunk = response.chunk() => chunk?,
                }
            );
            let Some(chunk) = chunk else {
                return Err(if received == expected {
                    EngineError::Message("Transport-only diagnostics cannot publish a file.".into())
                } else {
                    EngineError::Incomplete
                });
            };
            trace.received(chunk.len() as u64);
            received = received.saturating_add(chunk.len() as u64);
            if received > expected {
                return Err(EngineError::Message(
                    "Server sent more bytes than requested.".into(),
                ));
            }
        }
    }

    async fn hash_received_prefix(
        task: &DownloadTask,
        path: &Path,
        offset: u64,
        bytes: u64,
        cancel: &CancellationToken,
        rehashed_bytes: &AtomicU64,
    ) -> EngineResult<Sha256> {
        if bytes == 0 {
            return Ok(Sha256::new());
        }
        let span = task.health.guard(crate::health::Phase::PrefixHash);
        let result = crate::staging::prefix_hasher(path, offset, bytes, cancel)
            .await
            .map_err(|error| {
                if cancel.is_cancelled() {
                    EngineError::Cancelled
                } else {
                    EngineError::Io(error)
                }
            });
        span.observe(&result);
        if result.is_ok() {
            rehashed_bytes.fetch_add(bytes, Ordering::Relaxed);
        }
        result
    }

    /// Status, identity and exact Content-Range checks for a response a range
    /// worker opened. Worker 0's first response passed them when it arrived.
    async fn check_range_response(
        response: &reqwest::Response,
        probe: &ProbeResult,
        requested_range: bool,
        absolute_start: u64,
        range: ByteRange,
        policy: Option<&Arc<crate::performance::LivePolicy>>,
        active_workers_hint: usize,
    ) -> EngineResult<()> {
        if !response.status().is_success() || response.status() == StatusCode::NO_CONTENT {
            if response.status() == StatusCode::TOO_MANY_REQUESTS
                || response.status() == StatusCode::SERVICE_UNAVAILABLE
            {
                if let Some(policy) = policy {
                    policy.throttled();
                }
                let delay =
                    retry_after(response.headers(), Utc::now()).unwrap_or(Duration::from_secs(2));
                origin_budget(response.url())
                    .note_throttled(active_workers_hint, delay)
                    .await;
                return Err(EngineError::RetryAfter {
                    status: response.status(),
                    delay,
                });
            }
            return Err(EngineError::Http(response.status()));
        }
        origin_budget(response.url()).note_success();
        reject_html_page(response.headers())?;
        if probe
            .final_url
            .as_ref()
            .is_some_and(|expected| expected != response.url())
        {
            return Err(EngineError::Message(
                "Download redirect changed. Restart using the new source.".into(),
            ));
        }
        if let Some(expected) = &probe.validator {
            if !expected.matches(response.headers()) {
                return Err(EngineError::Observed(
                    crate::health::Cause::SourceChanged,
                    "File changed while downloading. Refresh the link and restart safely.",
                ));
            }
        }
        if requested_range && response.status() != StatusCode::PARTIAL_CONTENT {
            return Err(EngineError::RangeUnsupported);
        }
        if response.status() == StatusCode::PARTIAL_CONTENT {
            if !requested_range {
                return Err(EngineError::Message(
                    "Server sent an unsolicited partial representation.".into(),
                ));
            }
            let (actual_start, actual_end, actual_total) = parse_content_range(response.headers())
                .ok_or_else(|| {
                    EngineError::Observed(
                        crate::health::Cause::RangeInvalid,
                        "Server returned an invalid Content-Range.",
                    )
                })?;
            let expected_end = if range.end == u64::MAX {
                actual_end
            } else {
                range.end
            };
            if actual_start != absolute_start
                || actual_end != expected_end
                || actual_total != probe.total_bytes
            {
                return Err(EngineError::Observed(
                    crate::health::Cause::RangeInvalid,
                    "Server returned bytes outside the requested range.",
                ));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_segment(
        client: &Client,
        pool_index: usize,
        limiter: &RateLimiter,
        task: &Arc<DownloadTask>,
        cancel: &CancellationToken,
        url: &Url,
        part_dir: &Path,
        index: usize,
        segment: &SegmentCounter,
        probe: &ProbeResult,
        peer_rate: &AtomicU64,
        peers: &[SegmentCounter],
        worker_count: usize,
        shared: bool,
        live_peer_rate: &AtomicU64,
        recovery: PeerRecovery,
        rehashed_bytes: &AtomicU64,
        ephemeral: Option<&tail::Ephemeral>,
        handoff: Option<&tail::Handoff<'_>>,
        growth: Option<&grow::Growth>,
        coalescer: Option<&Arc<writer::SyncCoalescer>>,
        exclusive_stage: Option<&Arc<std::fs::File>>,
    ) -> EngineResult<tail::SegmentEnd> {
        let recover_peer = !matches!(recovery, PeerRecovery::Disabled);
        let may_retry = !matches!(
            recovery,
            PeerRecovery::Disabled | PeerRecovery::ObserveOnly(_)
        );
        let range = segment.range;
        let part_path = part_dir.join(format!("{}.part", if shared { 0 } else { index }));
        let expected_len = if range.end == u64::MAX {
            None
        } else {
            Some(range.len())
        };
        let saved = if let Some(ephemeral) = ephemeral {
            ephemeral.checkpoint(expected_len.unwrap_or(u64::MAX))
        } else if shared || peers.len() == 1 {
            part_checkpoint(part_dir, index, expected_len.unwrap_or(u64::MAX)).await?
        } else {
            None
        };
        let existing = if shared {
            saved.as_ref().map_or(0, |saved| saved.bytes)
        } else {
            match fs::metadata(&part_path).await {
                Ok(metadata) => metadata.len(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
                Err(error) => return Err(error.into()),
            }
        };

        if let Some(expected_len) = expected_len {
            if existing > expected_len {
                fs::remove_file(&part_path).await?;
            }
        }
        let mut existing = if expected_len.is_some_and(|expected| existing > expected) {
            0
        } else {
            existing
        };
        let mut part_hash = if shared {
            let hash = Self::hash_received_prefix(
                task,
                &part_path,
                range.start,
                existing,
                cancel,
                rehashed_bytes,
            )
            .await?;
            if saved
                .as_ref()
                .is_some_and(|saved| format!("{:x}", hash.clone().finalize()) != saved.sha256)
            {
                existing = 0;
                Some(Sha256::new())
            } else {
                Some(hash)
            }
        } else if peers.len() == 1 {
            existing = saved
                .as_ref()
                .map_or(existing, |saved| saved.bytes.min(existing));
            let hash =
                Self::hash_received_prefix(task, &part_path, 0, existing, cancel, rehashed_bytes)
                    .await?;
            Some(
                if saved
                    .as_ref()
                    .is_some_and(|saved| format!("{:x}", hash.clone().finalize()) != saved.sha256)
                {
                    existing = 0;
                    Sha256::new()
                } else {
                    hash
                },
            )
        } else {
            None
        };
        segment.downloaded.store(existing, Ordering::Relaxed);
        if expected_len == Some(existing) {
            if !shared {
                *task.received_sha256.lock().expect("received hash poisoned") =
                    part_hash.map(|hash| format!("{:x}", hash.finalize()));
            }
            return Ok(tail::SegmentEnd::Complete);
        }

        task.check_stopped(cancel)?;
        let policy = task
            .performance
            .lock()
            .expect("task performance poisoned")
            .clone();
        segment.waiting.store(false, Ordering::Relaxed);
        let absolute_start = range.start.saturating_add(existing);
        // A single stream with a file identity continues with a validated range
        // instead of starting over; a 200 answer restarts it on that response.
        let continue_range = !probe.accepts_ranges
            && existing > 0
            && probe.validator.is_some()
            && probe.total_bytes.is_some();
        let requested_range =
            continue_range || (probe.accepts_ranges && (range.end != u64::MAX || existing > 0));
        let request_for = |target: &Url| -> EngineResult<reqwest::RequestBuilder> {
            let mut request = client
                .get(target.clone())
                .headers(context_headers(task.request_context.as_ref())?)
                .header(ACCEPT_ENCODING, "identity");
            if requested_range && range.end != u64::MAX {
                request = request.header(RANGE, format!("bytes={absolute_start}-{}", range.end));
            } else if requested_range {
                request = request.header(RANGE, format!("bytes={absolute_start}-"));
            }
            if requested_range {
                if let Some(tag) = probe.validator.as_ref().and_then(Validator::if_range) {
                    request = request.header(IF_RANGE, tag);
                }
            }
            Ok(request)
        };
        let request_url = transfer_request_url(url, probe, task.request_context.as_ref());

        #[cfg(feature = "test-tools")]
        if let Some(trace) = &task.trace {
            trace.requests.fetch_add(1, Ordering::Relaxed);
        }
        // Worker 0 keeps the run's first response; it was checked when it arrived.
        let primary = ephemeral
            .is_none()
            .then(|| {
                task.prefetched
                    .lock()
                    .unwrap()
                    .take_if(|primary| primary.offset == absolute_start)
            })
            .flatten();
        let (response, mut leftover, carried) = match primary {
            Some(grow::Primary {
                response: grow::FirstResponse::Ready(response),
                leftover,
                proven,
                ..
            }) => (response, leftover, Some(proven)),
            Some(grow::Primary {
                response: grow::FirstResponse::Pending(first),
                ..
            }) => match first.arrive(probe, cancel).await? {
                Some((response, leftover, proven)) => (response, leftover, Some(proven)),
                // The GET did not answer for the file the HEAD described: ask
                // for this range like any other worker.
                None => (
                    send_admitted_with_pool(
                        client,
                        request_for(request_url)?,
                        cancel,
                        pool_index,
                        Some(&task.health),
                        None,
                        #[cfg(feature = "test-tools")]
                        task.trace.as_deref(),
                    )
                    .await?,
                    Vec::new(),
                    None,
                ),
            },
            None => (
                send_admitted_with_pool(
                    client,
                    request_for(request_url)?,
                    cancel,
                    pool_index,
                    Some(&task.health),
                    None,
                    #[cfg(feature = "test-tools")]
                    task.trace.as_deref(),
                )
                .await?,
                Vec::new(),
                None,
            ),
        };
        let mut response = response;
        if carried.is_none()
            && request_url != url
            && matches!(response.0.status().as_u16(), 400 | 401 | 403 | 404 | 410)
        {
            // The ephemeral route may have expired. Replay the original route
            // once, with ordinary redirect stripping and exact representation
            // checks below; no signed redirect URL is saved to the catalog.
            drop(response);
            #[cfg(feature = "test-tools")]
            if let Some(trace) = &task.trace {
                trace.requests.fetch_add(1, Ordering::Relaxed);
            }
            response = send_admitted_with_pool(
                client,
                request_for(url)?,
                cancel,
                pool_index,
                Some(&task.health),
                None,
                #[cfg(feature = "test-tools")]
                task.trace.as_deref(),
            )
            .await?;
        }
        segment.waiting.store(true, Ordering::Relaxed);
        let (mut response, origin_permit, global_permit) = response;
        #[cfg(feature = "test-tools")]
        if let Some(trace) = &task.trace {
            trace.protocol(response.version());
            if matches!(
                response.status(),
                StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
            ) {
                trace.refusals.fetch_add(1, Ordering::Relaxed);
            }
        }
        let restart = continue_range && carried.is_none() && response.status() == StatusCode::OK;
        let (requested_range, absolute_start) = if restart {
            existing = 0;
            part_hash = Some(Sha256::new());
            segment.downloaded.store(0, Ordering::Relaxed);
            (false, range.start)
        } else {
            (requested_range, absolute_start)
        };
        if carried.is_none() {
            Self::check_range_response(
                &response,
                probe,
                requested_range,
                absolute_start,
                range,
                policy.as_ref(),
                worker_count,
            )
            .await?;
            // Any valid 206 proves ranges; once worker 0 took the rest, stand down unwritten.
            if requested_range && growth.is_some_and(|growth| !growth.prove()) {
                return Ok(tail::SegmentEnd::StoodDown);
            }
        }

        #[cfg(feature = "test-tools")]
        if let Some(trace) = task
            .trace
            .as_deref()
            .filter(|_| carried.is_none() && transport_only_diagnostics())
        {
            if existing != 0
                || expected_len.is_none()
                || limiter.quantum() != usize::MAX
                || task.limiter.quantum() != usize::MAX
            {
                return Err(EngineError::Message("Transport-only diagnostics require fresh, known ranges and unlimited test limits.".into()));
            }
            segment.active.store(true, Ordering::Relaxed);
            let result =
                Self::receive_transport_only(response, expected_len.unwrap(), trace, cancel).await;
            segment.active.store(false, Ordering::Relaxed);
            return result.map(|_| tail::SegmentEnd::Complete);
        }

        let has_hash = part_hash.is_some();
        let mut writer = writer::SegmentWriter::open_with_exclusive(
            &part_path,
            shared,
            if shared {
                range.start + existing
            } else {
                existing
            },
            existing,
            policy
                .as_ref()
                .map_or(TRANSFER_BUFFER_SIZE, |p| p.buffer_bytes),
            part_hash,
            exclusive_stage.filter(|_| shared).cloned(),
        )?;
        segment.active.store(true, Ordering::Relaxed);
        let started = Instant::now();
        let mut progress_at = started;
        let mut progress_bytes = existing;
        let mut progress_body_wait = Duration::ZERO;
        let mut slow_progress = SlowProgress::default();
        let mut checkpoint_at = Instant::now();
        // Spread the initial durable writes without extending the recovery window.
        let mut checkpoint_delay =
            initial_checkpoint_interval(index, worker_count, expected_len.unwrap_or(0));
        #[cfg(feature = "test-tools")]
        if task.trace.is_some()
            && std::env::var("FETCHRAIL_TEST_CHECKPOINT_PHASE").is_ok_and(|value| value == "0")
        {
            checkpoint_delay = CHECKPOINT_INTERVAL;
        }
        #[cfg(test)]
        if !task.checkpoint_test_delay.is_zero() {
            checkpoint_delay = Duration::from_millis(100);
        }
        let (mut response_wait, mut watched_bytes, mut weak_windows) =
            (Duration::ZERO, existing, 0usize);
        let mut tail_windows = 0;
        let mut degradation_recorded = false;
        let mut handoff_requested = false;
        // Range workers are joined with join_all and are never aborted. Their owner
        // keeps task.running true until every checkpoint is drained; restart,
        // replan, removal and final publication must retain this invariant.
        let mut checkpoint_job: Option<tokio::task::JoinHandle<EngineResult<u64>>> = None;
        let wait_window = Duration::from_secs(3);
        let mut last_chunk_at = tokio::time::Instant::now();
        let mut last_peer_check_at = tokio::time::Instant::now();
        let stall_sleep = tokio::time::sleep(BODY_STALL);
        tokio::pin!(stall_sleep);
        let peer_sleep = tokio::time::sleep(wait_window);
        tokio::pin!(peer_sleep);
        let transfer = async {
            let mut written = existing;
            loop {
                task.check_stopped(cancel)?;
                let waiting_at = Instant::now();
                let mut peer_tick = false;
                let mut stall_tick = false;
                let item = if leftover.is_empty() {
                    transfer_span!(
                        task.trace.as_deref(),
                        Body,
                        tokio::select! {
                            item = response.chunk() => Some(item.transpose()),
                            _ = cancel.cancelled() => return Err(EngineError::Cancelled),
                            _ = &mut peer_sleep, if recover_peer => {
                                peer_tick = true;
                                None
                            },
                            _ = &mut stall_sleep => {
                                stall_tick = true;
                                None
                            },
                        }
                    )
                } else {
                    // Bytes worker 0 read past its previous boundary.
                    Some(Some(Ok(std::mem::take(&mut leftover).into())))
                };
                let waited = waiting_at.elapsed();
                response_wait += waited;
                progress_body_wait += waited;
                if stall_tick {
                    let silent = last_chunk_at.elapsed();
                    if silent >= BODY_STALL {
                        // A silent connection is replaced like a slow peer, before the read timeout.
                        task.health.failure(crate::health::Phase::Body);
                        return Err(EngineError::Slow(0));
                    }
                    stall_sleep.as_mut().reset(last_chunk_at + BODY_STALL);
                }
                if peer_tick {
                    let since_check = last_peer_check_at.elapsed();
                    if since_check < wait_window {
                        peer_sleep.as_mut().reset(last_peer_check_at + wait_window);
                    } else {
                        last_peer_check_at = tokio::time::Instant::now();
                        peer_sleep.as_mut().reset(last_peer_check_at + wait_window);
                        if recover_peer {
                            let peer = if limiter.is_unlimited() && task.limiter.is_unlimited() {
                                live_peer_rate.load(Ordering::Relaxed)
                            } else {
                                0
                            };
                            let waiting_rate = (written.saturating_sub(watched_bytes) as f64
                                / response_wait.as_secs_f64().max(0.001))
                                as u64;
                            let weak = crate::network::weak_peer(
                                written.saturating_sub(watched_bytes),
                                response_wait,
                                peer,
                                &mut weak_windows,
                            );
                            // Require half the slots to drain so one fast outlier cannot restart steady peers.
                            let tail_workers = policy
                                .as_ref()
                                .map_or(worker_count, |p| p.target.load(Ordering::Acquire))
                                .min(worker_count);
                            let draining = expected_len.is_some()
                                && peers
                                    .iter()
                                    .filter(|p| {
                                        p.downloaded.load(Ordering::Relaxed) < p.range.len()
                                    })
                                    .count()
                                    <= (tail_workers / 2).max(1);
                            // A replacement must also be compared with healthy current
                            // peers, or with demonstrated tail capacity after peers drain.
                            // Comparing only with an already-slow predecessor accepts
                            // an equally bad replacement regardless of remaining work.
                            let tail_peer = if limiter.is_unlimited() && task.limiter.is_unlimited()
                            {
                                match recovery {
                                    PeerRecovery::Replacement(previous)
                                    | PeerRecovery::ObserveOnly(previous) => {
                                        crate::network::replacement_reference(
                                            previous,
                                            peer,
                                            peer_rate.load(Ordering::Relaxed),
                                            draining,
                                        )
                                    }
                                    PeerRecovery::Peers if draining => {
                                        peer_rate.load(Ordering::Relaxed)
                                    }
                                    _ => 0,
                                }
                            } else {
                                0
                            };
                            let tail = crate::network::slow_tail(
                                written.saturating_sub(watched_bytes),
                                response_wait,
                                tail_peer,
                                expected_len.unwrap_or(0).saturating_sub(written),
                                &mut tail_windows,
                            );
                            if weak || tail {
                                if handoff.is_some_and(|handoff| {
                                    handoff.request(
                                        expected_len.unwrap_or(0).saturating_sub(written),
                                        waiting_rate,
                                        tail_peer.max(peer),
                                        tail_workers,
                                        limiter.is_unlimited() && task.limiter.is_unlimited(),
                                    )
                                }) {
                                    handoff_requested = true;
                                    break;
                                }
                                if may_retry {
                                    return Err(EngineError::Slow(waiting_rate));
                                }
                                if !degradation_recorded {
                                    // The retry budget is exhausted, not the diagnostic
                                    // budget. Preserve a valid progressing response and
                                    // expose that the slow source was retained.
                                    task.health.cause(crate::health::Cause::SlowPeer);
                                    task.health.retry_evidence(
                                        index,
                                        3,
                                        match recovery {
                                            PeerRecovery::ObserveOnly(before) => before,
                                            _ => 0,
                                        },
                                        Some(waiting_rate),
                                        rehashed_bytes.load(Ordering::Relaxed),
                                    );
                                    task.record
                                        .write()
                                        .await
                                        .extra
                                        .insert("slowSourceRetained".into(), json!(true));
                                    degradation_recorded = true;
                                }
                            }
                            watched_bytes = written;
                            response_wait = Duration::ZERO;
                        }
                    }
                }
                if checkpoint_job.as_ref().is_some_and(|job| job.is_finished()) {
                    let durable = checkpoint_job
                        .take()
                        .unwrap()
                        .await
                        .map_err(|e| EngineError::Message(e.to_string()))??;
                    let previous = segment.durable.swap(durable, Ordering::Relaxed);
                    task.health
                        .checkpoint_written
                        .fetch_add(durable.saturating_sub(previous), Ordering::Relaxed);
                }
                let Some(item) = item else {
                    continue;
                };
                let Some(chunk) = item else {
                    break;
                };
                let mut chunk = chunk.map_err(|error| {
                    task.health.failure(crate::health::Phase::Body);
                    EngineError::from(error)
                })?;
                last_chunk_at = tokio::time::Instant::now();
                let excess = expected_len.map_or(0, |expected| {
                    written
                        .saturating_add(chunk.len() as u64)
                        .saturating_sub(expected)
                });
                if excess > 0 {
                    if carried.is_none() {
                        return Err(EngineError::Message(
                            "Server sent more bytes than requested.".into(),
                        ));
                    }
                    // Worker 0's stream continues past this range; keep the rest for the next.
                    leftover = chunk.split_off(chunk.len() - excess as usize).to_vec();
                }
                let at_boundary = expected_len == Some(written + chunk.len() as u64);
                let must_end = carried.is_none() || probe.total_bytes == range.end.checked_add(1);
                if at_boundary && must_end {
                    // A legacy part can be recovered by file length alone. Keep
                    // the last chunk off disk until the body proves that length.
                    if !leftover.is_empty() {
                        return Err(EngineError::Message(
                            "Server sent more bytes than requested.".into(),
                        ));
                    }
                    let check_end = async {
                        while let Some(chunk) = response.chunk().await? {
                            // HTTP/2 can end a stream with an empty DATA frame.
                            if !chunk.is_empty() {
                                return Err(EngineError::Message(
                                    "Server sent more bytes than requested.".into(),
                                ));
                            }
                        }
                        Ok(())
                    };
                    transfer_span!(
                        task.trace.as_deref(),
                        Body,
                        tokio::select! {
                            result = tokio::time::timeout(BODY_STALL, check_end) =>
                                result.map_err(|_| EngineError::Slow(0))?,
                            _ = cancel.cancelled() => return Err(EngineError::Cancelled),
                        }
                    )?;
                }
                #[cfg(feature = "test-tools")]
                let _processing = task
                    .trace
                    .as_deref()
                    .map(|trace| trace.guard(trace::Phase::BodyProcessing));
                #[cfg(feature = "test-tools")]
                if let Some(trace) = &task.trace {
                    trace.received(chunk.len() as u64);
                }
                task.health
                    .received
                    .fetch_add(chunk.len() as u64, Ordering::Relaxed);
                written = written.saturating_add(chunk.len() as u64);
                if limiter.is_unlimited() && task.limiter.is_unlimited() {
                    task.check_stopped(cancel)?;
                    let writing_at = policy.as_ref().map(|_| Instant::now());
                    transfer_span!(task.trace.as_deref(), Write, writer.write_all(&chunk).await)?;
                    if let (Some(policy), Some(writing_at)) = (&policy, writing_at) {
                        policy.write_wait_ns.fetch_add(
                            writing_at.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                            Ordering::Relaxed,
                        );
                    }
                    segment
                        .downloaded
                        .fetch_add(chunk.len() as u64, Ordering::Relaxed);
                } else {
                    let mut offset = 0;
                    while offset < chunk.len() {
                        let size = limiter
                            .quantum()
                            .min(task.limiter.quantum())
                            .min(chunk.len() - offset);
                        transfer_span!(
                            task.trace.as_deref(),
                            Limiter,
                            limiter.acquire(size, cancel).await
                        )
                        .map_err(|_| EngineError::Cancelled)?;
                        transfer_span!(
                            task.trace.as_deref(),
                            Limiter,
                            task.limiter.acquire(size, cancel).await
                        )
                        .map_err(|_| EngineError::Cancelled)?;
                        task.check_stopped(cancel)?;
                        let writing_at = policy.as_ref().map(|_| Instant::now());
                        transfer_span!(
                            task.trace.as_deref(),
                            Write,
                            writer.write_all(&chunk[offset..offset + size]).await
                        )?;
                        if let (Some(policy), Some(writing_at)) = (&policy, writing_at) {
                            policy.write_wait_ns.fetch_add(
                                writing_at.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                                Ordering::Relaxed,
                            );
                        }
                        segment.downloaded.fetch_add(size as u64, Ordering::Relaxed);
                        offset += size;
                    }
                }
                if has_hash
                    && ephemeral.is_none()
                    && checkpoint_job.is_none()
                    && checkpoint_at.elapsed() >= checkpoint_delay
                {
                    let flush_started = Instant::now();
                    let snap =
                        transfer_span!(task.trace.as_deref(), Flush, writer.checkpoint().await)?;
                    let checkpoint = PartCheckpoint {
                        bytes: snap.written,
                        sha256: format!("{:x}", snap.hash.expect("hash enabled").finalize()),
                    };
                    let path = part_dir.join(format!("{index}.progress.json"));
                    let health = task.health.clone();
                    let coalescer = coalescer.cloned();
                    #[cfg(test)]
                    let test_delay = task.checkpoint_test_delay;
                    #[cfg(feature = "test-tools")]
                    let trace = task.trace.clone();
                    // A cloned handle only syncs. It never changes the shared seek
                    // offset; later append-only writes cannot mutate this prefix.
                    checkpoint_job = Some(tokio::spawn(async move {
                        transfer_span!(
                            health = Some(health.as_ref()),
                            trace.as_deref(),
                            Sync,
                            async {
                                #[cfg(test)]
                                if !test_delay.is_zero() {
                                    tokio::time::sleep(test_delay).await;
                                }
                                #[cfg(feature = "test-tools")]
                                if crate::platform::test_root().is_ok_and(|root| root.is_some()) {
                                    if let Some(delay) =
                                        std::env::var("FETCHRAIL_TEST_CHECKPOINT_DELAY_MS")
                                            .ok()
                                            .and_then(|v| v.parse::<u64>().ok())
                                            .filter(|&v| v <= 2000)
                                    {
                                        tokio::time::sleep(Duration::from_millis(delay)).await;
                                    }
                                }
                                if let Some(coalescer) = coalescer {
                                    coalescer.sync(snap.file).await
                                } else {
                                    let file = snap.file;
                                    tokio::task::spawn_blocking(move || file.sync_data())
                                        .await
                                        .map_err(std::io::Error::other)?
                                }
                            }
                            .await
                        )?;
                        transfer_span!(
                            health = Some(health.as_ref()),
                            trace.as_deref(),
                            Checkpoint,
                            write_staging_json(&path, &checkpoint).await
                        )?;
                        Ok(checkpoint.bytes)
                    }));
                    if let Some(policy) = &policy {
                        policy.write_wait_ns.fetch_add(
                            flush_started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                            Ordering::Relaxed,
                        );
                    }
                    checkpoint_at = Instant::now();
                    checkpoint_delay = CHECKPOINT_INTERVAL;
                }
                if progress_at.elapsed() >= Duration::from_secs(10) {
                    let elapsed = progress_at.elapsed();
                    if probe.accepts_ranges
                        && probe.validator.is_some()
                        && limiter.quantum() == usize::MAX
                        && task.limiter.quantum() == usize::MAX
                    {
                        let slow = slow_progress.observe(
                            written - progress_bytes,
                            elapsed,
                            progress_body_wait,
                            // A completed range cannot inflate the target as active peers drain.
                            if recover_peer {
                                let share = peer_rate.load(Ordering::Relaxed);
                                if peers
                                    .iter()
                                    .filter(|p| p.active.load(Ordering::Relaxed))
                                    .count()
                                    >= 2
                                {
                                    share.min(live_peer_rate.load(Ordering::Relaxed))
                                } else {
                                    share
                                }
                            } else {
                                0
                            },
                        );
                        peer_rate.fetch_max(slow_progress.best_rate as u64, Ordering::Relaxed);
                        if matches!(recovery, PeerRecovery::Peers)
                            && slow
                            && started.elapsed() >= Duration::from_secs(30)
                        {
                            return Err(EngineError::Slow(
                                (written.saturating_sub(progress_bytes) as f64
                                    / elapsed.as_secs_f64().max(0.001))
                                    as u64,
                            ));
                        }
                    } else {
                        slow_progress = SlowProgress::default();
                        peer_rate.store(0, Ordering::Relaxed);
                    }
                    progress_bytes = written;
                    progress_body_wait = Duration::ZERO;
                    progress_at = Instant::now();
                }
                if at_boundary {
                    break;
                }
            }
            Ok::<(), EngineError>(())
        }
        .await;
        segment.active.store(false, Ordering::Relaxed);
        segment.waiting.store(true, Ordering::Relaxed);
        // Drain even when receiving failed or was cancelled, before any newer
        // checkpoint can use the same key. No background journal outlives a range.
        let checkpoint_error = if let Some(job) = checkpoint_job.take() {
            match job
                .await
                .map_err(|e| EngineError::Message(e.to_string()))
                .and_then(|result| result)
            {
                Ok(durable) => {
                    let previous = segment.durable.swap(durable, Ordering::Relaxed);
                    task.health
                        .checkpoint_written
                        .fetch_add(durable.saturating_sub(previous), Ordering::Relaxed);
                    None
                }
                Err(error) => Some(error),
            }
        } else {
            None
        };
        let durable_at = Instant::now();
        let finished = transfer_span!(task.trace.as_deref(), Flush, writer.finish().await)?;
        let out_file = finished.file;
        let final_hash = finished.hash;
        if transfer.is_err() || final_hash.is_some() {
            let sync_file = out_file.try_clone()?;
            transfer_span!(
                task.trace.as_deref(),
                Sync,
                async {
                    if let Some(coalescer) = coalescer {
                        coalescer.sync(sync_file).await
                    } else {
                        tokio::task::spawn_blocking(move || sync_file.sync_data())
                            .await
                            .map_err(std::io::Error::other)?
                    }
                }
                .await
            )?;
        }
        let received_digest = final_hash
            .as_ref()
            .map(|hash| format!("{:x}", hash.clone().finalize()));
        if let Some(hash) = received_digest.as_ref() {
            let durable = finished.written;
            if let Some(ephemeral) = ephemeral {
                // Child proof belongs only to this joined wave. It must never
                // overwrite the canonical parent's restart checkpoint.
                ephemeral.commit(durable, hash.clone());
            } else {
                transfer_span!(
                    task.trace.as_deref(),
                    Checkpoint,
                    write_staging_json(
                        &part_dir.join(format!("{index}.progress.json")),
                        &PartCheckpoint {
                            bytes: durable,
                            sha256: hash.clone()
                        },
                    )
                    .await
                )?;
            }
            let previous = segment.durable.swap(durable, Ordering::Relaxed);
            if ephemeral.is_none() {
                task.health
                    .checkpoint_written
                    .fetch_add(durable.saturating_sub(previous), Ordering::Relaxed);
            }
        }
        if let Some(policy) = &policy {
            policy.write_wait_ns.fetch_add(
                durable_at.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                Ordering::Relaxed,
            );
        }
        if let Some(error) = checkpoint_error {
            return Err(error);
        }
        transfer?;
        if handoff_requested {
            return Ok(tail::SegmentEnd::Yielded(final_hash));
        }

        // Completed peers also establish sustained speed for a range slow from its first byte.
        let received = finished.written.saturating_sub(existing);
        if received >= 256 * 1024
            && started.elapsed() >= Duration::from_millis(500)
            && limiter.is_unlimited()
            && task.limiter.is_unlimited()
        {
            peer_rate.fetch_max(
                (received as f64 / started.elapsed().as_secs_f64()) as u64,
                Ordering::Relaxed,
            );
        }

        if let Some(expected_len) = expected_len {
            let actual = if shared {
                finished.written
            } else {
                // Query the writer's handle: Windows path metadata can lag an open writer.
                out_file.metadata()?.len()
            };
            if actual != expected_len {
                let sync_file = out_file.try_clone()?;
                tokio::task::spawn_blocking(move || sync_file.sync_data())
                    .await
                    .map_err(|e| EngineError::Message(e.to_string()))??;
                return Err(EngineError::Incomplete);
            }
        }
        if !shared && peers.len() == 1 {
            *task.received_sha256.lock().expect("received hash poisoned") = received_digest;
        }
        if let Some(proven) = carried.filter(|_| range.end != u64::MAX) {
            // Park the still-open first stream at the boundary for whoever continues.
            if probe.total_bytes.is_some_and(|total| range.end + 1 < total) {
                *task.prefetched.lock().unwrap() = Some(grow::Primary {
                    response: grow::FirstResponse::Ready((response, origin_permit, global_permit)),
                    offset: range.end + 1,
                    leftover,
                    proven,
                });
            }
        }
        Ok(tail::SegmentEnd::Complete)
    }

    fn spawn_progress_reporter(
        self: &Arc<Self>,
        task: Arc<DownloadTask>,
        segments: Arc<Mutex<Segments>>,
        stop: CancellationToken,
        total: Option<u64>,
    ) -> tauri::async_runtime::JoinHandle<()> {
        let manager = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut ticker = interval(Duration::from_millis(180));
            let mut last_instant = Instant::now();
            let mut last_bytes = Vec::<u64>::new();
            let mut speeds = Vec::<f64>::new();
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = ticker.tick() => {
                        let current = current_segments(&segments);
                        task.health.sample(manager.limiter.quantum() == usize::MAX && task.limiter.quantum() == usize::MAX);
                        #[cfg(feature = "test-tools")]
                        if let Some(trace) = &task.trace {trace.durable_bytes.store(current.iter().map(|s|s.durable.load(Ordering::Relaxed)).sum(),Ordering::Relaxed);}
                        let now = Instant::now();
                        let elapsed = now.duration_since(last_instant).as_secs_f64().max(0.001);
                        // A range fallback replaces the layout; its speeds start over.
                        if last_bytes.len() != current.len() {
                            last_bytes = current
                                .iter()
                                .map(|segment| segment.downloaded.load(Ordering::Relaxed))
                                .collect();
                            speeds = vec![0.0; current.len()];
                        }
                        let mut raw_speed = 0.0;
                        let mut receiving_ranges = 0;
                        let mut connecting_ranges = 0;
                        let tail_samples = task.tail_progress.sample();
                        let mut logical_bytes = Vec::with_capacity(current.len());
                        for (index, segment) in current.iter().enumerate() {
                            let tail = tail_samples.iter().find(|sample| sample.parent_index == index);
                            let canonical = segment.downloaded.load(Ordering::Relaxed);
                            let bytes = tail.map_or(canonical, |sample| sample.downloaded.max(canonical).min(segment.range.len()));
                            logical_bytes.push(bytes);
                            if bytes < last_bytes[index] { speeds[index] = 0.0; }
                            let instant_speed =
                                bytes.saturating_sub(last_bytes[index]) as f64 / elapsed;
                            raw_speed += instant_speed;
                            if let Some(sample) = tail {
                                receiving_ranges += sample.receiving;
                                connecting_ranges += sample.connecting;
                            } else {
                                let active = segment.active.load(Ordering::Relaxed);
                                if active && bytes > last_bytes[index] { receiving_ranges += 1; }
                                if !active && !segment.waiting.load(Ordering::Relaxed) && bytes < segment.range.len() { connecting_ranges += 1; }
                            }
                            speeds[index] = if speeds[index] == 0.0 {
                                instant_speed
                            } else {
                                speeds[index] * 0.72 + instant_speed * 0.28
                            };
                            last_bytes[index] = bytes;
                        }
                        task.health.transfer_progress(logical_bytes.iter().sum(), total, receiving_ranges);
                        let mut progress = segment_progress(&current, &speeds);
                        for sample in &tail_samples {
                            if let Some(part) = progress.get_mut(sample.parent_index) {
                                part.downloaded_bytes = logical_bytes[sample.parent_index];
                                part.active = sample.active > 0;
                                part.waiting = sample.active == 0 && sample.connecting == 0;
                            }
                        }
                        task.record.write().await.extra.insert("tailUncommittedBytes".into(), json!(tail_samples.iter().map(|sample| sample.uncommitted_bytes).sum::<u64>()));
                        manager
                            .update_progress_record(&task, progress, total, raw_speed as u64, receiving_ranges, connecting_ranges)
                            .await;
                        last_instant = now;
                    }
                }
            }
        })
    }

    async fn update_progress_record(
        &self,
        task: &Arc<DownloadTask>,
        segments: Vec<SegmentProgress>,
        total: Option<u64>,
        raw_speed_bps: u64,
        receiving: usize,
        connecting: usize,
    ) {
        let downloaded = segments
            .iter()
            .map(|part| part.downloaded_bytes)
            .sum::<u64>();
        let speed = segments.iter().map(|part| part.speed_bps).sum::<u64>();
        let effective_settings = self.settings.read().await;
        let connections = task
            .performance
            .lock()
            .expect("task performance poisoned")
            .as_ref()
            .map(|p| p.target.load(Ordering::Relaxed));
        let (file_limit, requested) = {
            let record = task.record.read().await;
            (
                record.speed_limit_bps,
                record.requested_connections.unwrap_or(record.connections),
            )
        };
        task.health.runtime_policy(
            connections.unwrap_or(requested),
            file_limit,
            effective_settings.speed_limit_bps,
            cfg!(windows) && effective_settings.windows_attachment_check,
        );
        drop(effective_settings);
        let planned = segments.len();
        #[cfg(feature = "test-tools")]
        if let Some(trace) = &task.trace {
            let target = task
                .performance
                .lock()
                .expect("task performance poisoned")
                .as_ref()
                .map(|policy| policy.target.load(Ordering::Relaxed));
            trace.sample(
                downloaded,
                &segments,
                match target {
                    Some(target) => target,
                    None => task.record.read().await.connections,
                },
            );
        }
        let snapshot = {
            let mut record = task.record.write().await;
            let qualified = task.qualified_mirrors.lock().unwrap().clone();
            if let Some(statuses) = record
                .extra
                .get_mut("mirrorStatus")
                .and_then(serde_json::Value::as_array_mut)
            {
                for source in qualified {
                    if let Some(entry) = statuses
                        .iter_mut()
                        .find(|entry| entry["source"] == source.ordinal)
                    {
                        entry["attempts"] = json!(source.attempts.load(Ordering::Relaxed));
                        entry["failures"] = json!(source.failures.load(Ordering::Relaxed));
                    }
                }
            }
            record.downloaded_bytes = downloaded;
            record
                .extra
                .insert("receivingConnections".into(), json!(receiving));
            record
                .extra
                .insert("connectingConnections".into(), json!(connecting));
            record.extra.insert("plannedRanges".into(), json!(planned));
            record.extra.insert(
                "rawSpeedBps".into(),
                json!(if task.paused.load(Ordering::Acquire) {
                    0
                } else {
                    raw_speed_bps
                }),
            );
            record.extra.insert("etaScope".into(), json!("receiving"));
            let (tcp_conns, tcp_lower_bound, http1_reqs, http2_streams) =
                task.health.transport_counts();
            record
                .extra
                .insert("tcpConnections".into(), json!(tcp_conns));
            record
                .extra
                .insert("tcpConnectionsLowerBound".into(), json!(tcp_lower_bound));
            record
                .extra
                .insert("http1Requests".into(), json!(http1_reqs));
            record
                .extra
                .insert("http2Streams".into(), json!(http2_streams));
            record.segments = compact_segments(segments);
            record.speed_bps = if task.paused.load(Ordering::Acquire) {
                0
            } else {
                speed
            };
            record.eta_seconds = match (total, speed) {
                (Some(total), speed) if speed > 0 && total > downloaded => {
                    Some((total - downloaded).div_ceil(speed))
                }
                (Some(total), _) if downloaded >= total => Some(0),
                _ => None,
            };
            record.clone()
        };
        self.emit_progress(&snapshot);
    }

    async fn probe(
        &self,
        url: &Url,
        context: Option<&BrowserRequestContext>,
        health: Option<&crate::health::Health>,
    ) -> EngineResult<ProbeResult> {
        Self::probe_with_client(&self.client, url, context, health).await
    }

    async fn probe_with_client(
        client: &Client,
        url: &Url,
        context: Option<&BrowserRequestContext>,
        health: Option<&crate::health::Health>,
    ) -> EngineResult<ProbeResult> {
        Ok(Self::first_response(client, url, context, health, false)
            .await?
            .0)
    }

    /// A manual start's first GET streams as worker 0. If it has not answered
    /// after `HEAD_AFTER`, a HEAD asks for the file's description as well: on
    /// a server slow to answer GETs the range workers then start without
    /// waiting for it, and worker 0 takes the GET when it answers (see `grow`).
    /// The HEAD goes out after the GET, so a single-use link is spent by the GET.
    async fn first_or_head(
        client: &Client,
        url: &Url,
        context: Option<BrowserRequestContext>,
        health: Arc<crate::health::Health>,
    ) -> EngineResult<(ProbeResult, Option<grow::Primary>)> {
        let mut first = grow::FirstGet::spawn({
            let (client, url, context) = (client.clone(), url.clone(), context.clone());
            async move {
                Self::first_response(&client, &url, context.as_ref(), Some(&health), true).await
            }
        });
        let head = async {
            tokio::time::sleep(HEAD_AFTER).await;
            Self::head_probe(client, url, context.as_ref()).await
        };
        let described = tokio::select! {
            answer = &mut first => return answer,
            described = head => described,
        };
        match described {
            Some(probe) => Ok((probe, Some(grow::Primary::pending(first)))),
            None => first.await,
        }
    }

    /// A HEAD that fully describes a file the engine can split, or None.
    async fn head_probe(
        client: &Client,
        url: &Url,
        context: Option<&BrowserRequestContext>,
    ) -> Option<ProbeResult> {
        let request = client
            .head(url.clone())
            .headers(context_headers(context).ok()?)
            .header(ACCEPT_ENCODING, "identity");
        let response = Self::metadata_request(client, request, url, None)
            .await
            .ok()?;
        let headers = response.0.headers();
        let suggested_file_name = file_name_from_headers(headers);
        // The ranges must come from the resource the GET answers for, and its
        // name must not wait for the GET: no redirect, and a name from the
        // HEAD or the URL itself.
        if response.0.url() != url || (suggested_file_name.is_none() && !names_a_file(url)) {
            return None;
        }
        let splits = response.0.status() == StatusCode::OK
            && reject_html_page(headers).is_ok()
            && headers
                .get(header::ACCEPT_RANGES)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("bytes"));
        let total = content_length_from_headers(headers).filter(|total| splits && *total > 1)?;
        Some(ProbeResult {
            total_bytes: Some(total),
            accepts_ranges: true,
            suggested_file_name,
            validator: Some(representation_validator(headers)?),
            final_url: Some(response.0.url().clone()),
        })
    }

    /// One GET supplies status, length, validator and filename. A fresh start
    /// asks for `bytes=0-` and keeps that response open as worker 0's stream;
    /// otherwise a one-byte range is enough. A server that ignores Range
    /// answers 200 with the whole file, which is kept for the same reason.
    async fn first_response(
        client: &Client,
        url: &Url,
        context: Option<&BrowserRequestContext>,
        health: Option<&crate::health::Health>,
        open: bool,
    ) -> EngineResult<(ProbeResult, Option<grow::Primary>)> {
        let request = |range: Option<&str>| -> EngineResult<reqwest::RequestBuilder> {
            let request = client
                .get(url.clone())
                .headers(context_headers(context)?)
                .header(ACCEPT_ENCODING, "identity");
            Ok(match range {
                Some(range) => request.header(RANGE, range),
                None => request,
            })
        };
        let range = if open { "bytes=0-" } else { "bytes=0-0" };
        let mut response =
            Self::metadata_request(client, request(Some(range))?, url, health).await?;
        let bounded = open
            && matches!(
                response.0.status(),
                StatusCode::BAD_REQUEST | StatusCode::RANGE_NOT_SATISFIABLE
            );
        if bounded {
            drop(response);
            response =
                Self::metadata_request(client, request(Some("bytes=0-0"))?, url, health).await?;
        }
        if response.0.status() == StatusCode::RANGE_NOT_SATISFIABLE {
            // An empty file has no satisfiable byte range.
            drop(response);
            response = Self::metadata_request(client, request(None)?, url, health).await?;
        }
        let status = response.0.status();
        // 204 succeeds without a file; range responses get the same check.
        if !status.is_success() || status == StatusCode::NO_CONTENT {
            return Err(EngineError::Http(status));
        }
        let headers = response.0.headers();
        reject_html_page(headers)?;
        let validator = representation_validator(headers);
        let (total, ranged, to_end) = if status == StatusCode::PARTIAL_CONTENT {
            let (start, end, total) = parse_content_range(headers).ok_or_else(|| {
                EngineError::Message("Server returned an invalid Content-Range.".into())
            })?;
            if start != 0 || ((!open || bounded) && end != 0) {
                return Err(EngineError::Message(
                    "Server returned an invalid probe range.".into(),
                ));
            }
            // Some servers cap a range; only a body that runs to the end can be worker 0.
            (total, true, total.is_some_and(|total| end + 1 == total))
        } else {
            (content_length_from_headers(headers), false, true)
        };
        let probe = ProbeResult {
            // Even a zero-length GET probe must not bypass the actual full-body transfer.
            total_bytes: total.filter(|bytes| *bytes > 0),
            accepts_ranges: ranged && total.is_some_and(|total| total > 0) && validator.is_some(),
            suggested_file_name: file_name_from_headers(headers),
            validator,
            final_url: Some(response.0.url().clone()),
        };
        // An empty answer to a range request is metadata, never the file's body.
        let keep = to_end && ((open && !bounded) || !ranged) && total != Some(0);
        Ok((probe, keep.then(|| grow::Primary::new(response, ranged))))
    }

    async fn metadata_request(
        client: &Client,
        request: reqwest::RequestBuilder,
        _url: &Url,
        health: Option<&crate::health::Health>,
    ) -> EngineResult<VerifiedResponse> {
        for attempt in 0..3 {
            let (response, origin_permit, global_permit) = send_admitted(
                client,
                request.try_clone().ok_or_else(|| {
                    EngineError::Message("Metadata request cannot be replayed.".into())
                })?,
                &CancellationToken::new(),
                health,
                #[cfg(feature = "test-tools")]
                None,
            )
            .await?;
            let origin = origin_budget(response.url());
            let status = response.status();
            if !matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
            ) {
                return Ok((response, origin_permit, global_permit));
            }
            let delay = retry_after(response.headers(), Utc::now())
                .unwrap_or_else(|| retry_backoff(attempt));
            if attempt < 2 && delay <= Duration::from_secs(3600) {
                if let Some(health) = health {
                    health.cause(if status == StatusCode::TOO_MANY_REQUESTS {
                        crate::health::Cause::Http429
                    } else {
                        crate::health::Cause::Http503
                    });
                }
            }
            origin.cool_down(delay).await;
            drop(response);
            // A server cooldown must not occupy admission slots needed by unrelated jobs.
            drop(origin_permit);
            drop(global_permit);
            if attempt == 2 || delay > Duration::from_secs(3600) {
                return Err(EngineError::RetryAfter { status, delay });
            }
            // The caller selects against cancellation, including this server cooldown.
            transfer_span!(
                health = health,
                None::<&trace::Trace>,
                Retry,
                tokio::time::sleep(delay).await
            );
        }
        unreachable!()
    }

    async fn merge_parts(
        &self,
        task: &Arc<DownloadTask>,
        cancel: &CancellationToken,
        part_dir: &Path,
        ranges: &[ByteRange],
        exclusive_stage: Option<Arc<std::fs::File>>,
    ) -> EngineResult<(PathBuf, std::fs::File)> {
        let record = task.record.read().await.clone();
        let requested = PathBuf::from(&record.destination);
        let parent = requested
            .parent()
            .ok_or_else(|| EngineError::Message("Invalid destination path.".into()))?;
        fs::create_dir_all(parent).await?;
        let desired_name = requested
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("download");
        let total = record.total_bytes.unwrap_or(record.downloaded_bytes);
        let ranges = if shared_staging(part_dir).await? {
            vec![ByteRange {
                start: 0,
                end: total - 1,
            }]
        } else {
            ranges.to_vec()
        };
        let manifest_bytes = fs::read(part_dir.join("transfer.json")).await?;
        let fingerprint = format!("{:x}", Sha256::digest(&manifest_bytes));
        let checkpoint_path = part_dir.join("merge.json");
        let prefix = format!(".{}.{}.", safe_file_name(desired_name), record.id);
        #[cfg(windows)]
        let suffix = private_assembly_suffix(desired_name);
        #[cfg(not(windows))]
        let suffix = ".fetchrail-part".to_owned();
        #[cfg(feature = "test-tools")]
        let suffix = if task.trace.is_some()
            && std::env::var("FETCHRAIL_TEST_PRESERVE_EXTENSION").is_ok_and(|value| value == "0")
        {
            ".fetchrail-part".to_owned()
        } else {
            suffix
        };
        let checkpoint = fs::read(&checkpoint_path)
            .await
            .ok()
            .and_then(|bytes| serde_json::from_slice::<MergeCheckpoint>(&bytes).ok())
            .filter(|saved| {
                saved.total == total
                    && saved.fingerprint == fingerprint
                    && saved.expected_sha256 == record.expected_sha256
                    && owned_assembly_name(&saved.file_name, desired_name, record.id)
            });
        let temp_name = checkpoint
            .as_ref()
            .map(|c| c.file_name.clone())
            .unwrap_or_else(|| format!("{prefix}{}{suffix}", Uuid::new_v4()));
        let mut temp_path = parent.join(temp_name);
        let recovered = checkpoint
            .as_ref()
            .and_then(|saved| saved.identity.as_ref())
            .is_some_and(|saved| {
                open_publication_file(&temp_path)
                    .is_ok_and(|(identity, length, _)| identity == *saved && length == total)
            });
        let (assembled_identity, linked) = if !recovered {
            let _assembly_health_span = task.health.guard(crate::health::Phase::Assembly);
            #[cfg(feature = "test-tools")]
            if let Some(trace) = &task.trace {
                trace.phase(trace::Phase::Assembly);
            }
            // Never truncate a stale checkpoint or a file planted at its saved path.
            temp_path = parent.join(format!("{prefix}{}{suffix}", Uuid::new_v4()));
            let merged = Arc::new(AtomicU64::new(0));
            // Batch disk I/O on one worker instead of scheduling every small read and write.
            let mut worker = tokio::task::spawn_blocking({
                let part_dir = part_dir.to_owned();
                let temp_path = temp_path.clone();
                let ranges = ranges.to_vec();
                let merged = merged.clone();
                let expected = if cfg!(windows) {
                    None
                } else {
                    record.expected_sha256.clone()
                };
                let cancel = cancel.clone();
                move || {
                    join_parts_cancellable(
                        &part_dir,
                        &temp_path,
                        &ranges,
                        total,
                        &merged,
                        expected.as_deref(),
                        &cancel,
                    )?;
                    let (identity, length, _) = open_publication_file(&temp_path)?;
                    Ok((identity, length))
                }
            });
            let started = Instant::now();
            let mut ticker = interval(Duration::from_millis(180));
            let result = loop {
                tokio::select! {
                    result = &mut worker => break result
                        .map_err(|error| EngineError::Message(format!("Joining parts failed: {error}")))
                        .and_then(|result| result),
                    _ = ticker.tick() => {
                        let joined = merged.load(Ordering::Relaxed);
                        let speed = (joined as f64 / started.elapsed().as_secs_f64().max(0.001)) as u64;
                        let snapshot = {
                            let mut record = task.record.write().await;
                            record.merged_bytes = joined;
                            record.speed_bps = speed;
                            record.eta_seconds = (speed > 0 && joined < total)
                                .then(|| (total - joined).div_ceil(speed));
                            record.clone()
                        };
                        self.emit_progress(&snapshot);
                    }
                }
            };
            let (identity, length) = match result {
                Ok(assembled) => assembled,
                Err(error) => {
                    // A renamed staging file that could not go back stays for the resume.
                    if fs::try_exists(part_dir.join("0.part"))
                        .await
                        .unwrap_or(false)
                        || ranges.len() > 1
                    {
                        let _ = fs::remove_file(&temp_path).await;
                    }
                    return Err(error);
                }
            };
            // A rename (no hard links on this drive) copies nothing either.
            let linked = ranges.len() == 1
                && open_publication_file(&part_dir.join("0.part"))
                    .map_or(true, |v| v.0 == identity);
            task.health.assembly(
                if linked {
                    crate::health::AssemblyMode::HardLink
                } else {
                    crate::health::AssemblyMode::Copy
                },
                if linked { 0 } else { total },
            );
            #[cfg(feature = "test-tools")]
            if let Some(trace) = &task.trace {
                trace.span(trace::Phase::Assembly, started.elapsed());
                if linked {
                    trace.linked.fetch_add(1, Ordering::Relaxed);
                }
            }
            if length != total {
                return Err(EngineError::Message(
                    "Assembled file changed size; staging preserved.".into(),
                ));
            }
            write_staging_json(
                &checkpoint_path,
                &MergeCheckpoint {
                    file_name: temp_path.file_name().unwrap().to_str().unwrap().into(),
                    total,
                    fingerprint: fingerprint.clone(),
                    expected_sha256: record.expected_sha256.clone(),
                    identity: Some(identity.clone()),
                },
            )
            .await?;
            (Some(identity), linked)
        } else {
            (None, false)
        };
        if recovered {
            task.health
                .assembly(crate::health::AssemblyMode::Recovered, 0);
        }
        let scan_identity = match assembled_identity {
            Some(identity) => identity,
            None => {
                let path = temp_path.clone();
                tokio::task::spawn_blocking(move || open_publication_file(&path).map(|v| v.0))
                    .await
                    .map_err(|e| EngineError::Message(e.to_string()))??
            }
        };
        let complete_hashes = if record.expected_sha256.is_none() {
            completed_shared_hashes(part_dir, total).await?
        } else {
            None
        };
        let mut expected_sha256 = record.expected_sha256.clone().or_else(|| {
            if complete_hashes.is_none() {
                task.received_sha256
                    .lock()
                    .expect("received hash poisoned")
                    .clone()
            } else {
                None
            }
        });
        task.health
            .verification(if record.expected_sha256.is_some() {
                crate::health::VerificationRoute::ExpectedWholeFile
            } else if complete_hashes.is_some() {
                crate::health::VerificationRoute::RangeHashes
            } else if expected_sha256.is_some() {
                crate::health::VerificationRoute::ReceivedWholeFile
            } else {
                crate::health::VerificationRoute::LegacyBeforeAndAfter
            });
        if complete_hashes.is_none() && expected_sha256.is_none() {
            // Legacy assemblies have no receive-time proof; capture their content before scanning.
            let path = temp_path.clone();
            let token = cancel.clone();
            let (_, _, hash) = transfer_span!(
                task.trace.as_deref(),
                Verify,
                tokio::task::spawn_blocking(move || file_fingerprint(&path, &token)).await
            )
            .map_err(|e| EngineError::Message(e.to_string()))??;
            expected_sha256 = Some(hash);
        }
        // Assembly is done; Windows attachment policy can still spend time scanning the file.
        let snapshot = {
            let mut record = task.record.write().await;
            record.merged_bytes = total;
            record.speed_bps = 0;
            record.eta_seconds = None;
            record.clone()
        };
        self.emit_record(&snapshot);
        #[cfg(feature = "test-tools")]
        if task.trace.is_some()
            && std::env::var("FETCHRAIL_TEST_HOLD_FINALIZATION").is_ok_and(|value| value == "1")
        {
            let root = crate::platform::test_root()
                .map_err(|_| EngineError::Message("Invalid isolated finalization fixture.".into()))?
                .ok_or_else(|| {
                    EngineError::Message("Finalization fixture requires an isolated root.".into())
                })?;
            let hold = root.join("hold-finalization");
            let metadata = fs::symlink_metadata(&hold).await?;
            if !metadata.file_type().is_file() || metadata.len() > 16 {
                return Err(EngineError::Message(
                    "Invalid finalization fixture control.".into(),
                ));
            }
            let mut ready = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(root.join("finalization-ready"))
                .await?;
            ready.write_all(snapshot.id.to_string().as_bytes()).await?;
            ready.flush().await?;
            drop(ready);
            let deadline = Instant::now() + Duration::from_secs(20);
            while fs::try_exists(&hold).await? {
                if Instant::now() >= deadline {
                    return Err(EngineError::Message(
                        "Isolated finalization fixture timed out.".into(),
                    ));
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(25)) => {},
                    _ = cancel.cancelled() => return Err(EngineError::Cancelled),
                }
            }
        }
        #[cfg(feature = "test-tools")]
        if task.trace.is_some()
            && std::env::var("FETCHRAIL_TEST_FINALIZE_DELAY").is_ok_and(|value| value == "1")
        {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(2)) => {},
                _ = cancel.cancelled() => return Err(EngineError::Cancelled),
            }
        }
        #[cfg(feature = "test-tools")]
        if let Some(trace) = &task.trace {
            trace.phase(trace::Phase::Attachment);
        }
        let windows_attachment_check = {
            let settings = self.settings.read().await;
            let check = cfg!(windows) && settings.windows_attachment_check;
            task.health.runtime_policy(
                record.requested_connections.unwrap_or(record.connections),
                record.speed_limit_bps,
                settings.speed_limit_bps,
                check,
            );
            check
        };
        #[cfg(not(windows))]
        let _ = windows_attachment_check;
        #[cfg(windows)]
        let attachment_source_url = if remote_transport::is_remote_url(&Url::parse(&record.url)?) {
            // Windows attachment metadata must never embed remote login details.
            record.clone().public_view().url
        } else {
            record.url.clone()
        };
        #[cfg(windows)]
        let measured_scan_ms = Arc::new(AtomicU64::new(u64::MAX));
        #[cfg(windows)]
        if windows_attachment_check {
            self.set_finalizing_phase(task, Some("security_scan"), None)
                .await;
        }
        #[cfg(windows)]
        let mut exclusive_stage = exclusive_stage;
        #[cfg(not(windows))]
        let _ = (exclusive_stage, linked);
        #[cfg(windows)]
        let exclusive_verified = if !recovered
            && linked
            && record.expected_sha256.is_none()
            && complete_hashes.is_some()
            && exclusive_stage
                .as_ref()
                .is_some_and(|handle| Arc::strong_count(handle) == 1)
        {
            let exclusive_file = exclusive_stage.take().unwrap();
            let hashes = complete_hashes.clone().unwrap();
            let path = temp_path.clone();
            let expected_id = scan_identity.clone();
            let url = attachment_source_url.clone();
            let name = desired_name.to_owned();
            let token = cancel.clone();
            let scan_health = task.health.clone();
            let runtime = tokio::runtime::Handle::current();
            let scan_ran = Arc::new(AtomicBool::new(false));
            let scan_ran_flag = scan_ran.clone();
            let measured_scan_ms = Arc::new(AtomicU64::new(u64::MAX));
            let scan_elapsed = measured_scan_ms.clone();
            #[cfg(feature = "test-tools")]
            let scan_trace = task.trace.clone();
            let outcome = tokio::task::spawn_blocking(
                move || -> EngineResult<Option<VerifiedPublication>> {
                    // Arm ScanWatch while exclusive_file still holds FILE_SHARE_READ so
                    // write-exclusion hands off directly to the kernel oplock (0 ns gap).
                    let Ok((identity, bytes, observed)) =
                        open_publication_file_with_access(&path, PublicationAccess::Observe)
                    else {
                        drop(exclusive_file);
                        return Ok(None);
                    };
                    if identity != expected_id || bytes != total {
                        drop(exclusive_file);
                        return Ok(None);
                    }
                    let Some(watch) = crate::platform::ScanWatch::new(observed) else {
                        drop(exclusive_file);
                        return Ok(None);
                    };
                    drop(exclusive_file);
                    if !watch.unchanged() {
                        return Ok(None);
                    }
                    let scan_started = Instant::now();
                    let scan_res = transfer_span!(
                        health = Some(scan_health.as_ref()),
                        scan_trace.as_deref(),
                        Attachment,
                        runtime.block_on(crate::platform::mark_download(
                            &path,
                            &url,
                            &name,
                            windows_attachment_check,
                            &token,
                            Some(scan_health.clone()),
                            #[cfg(feature = "test-tools")]
                            scan_trace.clone(),
                        ))
                    );
                    scan_ran_flag.store(true, Ordering::Release);
                    if windows_attachment_check {
                        scan_elapsed
                            .store(crate::health::ms(scan_started.elapsed()), Ordering::Release);
                    }
                    scan_res?;
                    let (identity, bytes, protected) =
                        open_publication_file_with_access(&path, PublicationAccess::Publish)?;
                    if identity != expected_id || bytes != total {
                        return Err(EngineError::Message(
                            "File changed during attachment processing; no file was published."
                                .into(),
                        ));
                    }
                    let unchanged = watch.unchanged();
                    drop(watch);
                    Ok(unchanged.then_some(VerifiedPublication {
                        identity,
                        file: protected,
                        sha256: String::new(),
                        range_sha256: hashes,
                    }))
                },
            )
            .await
            .map_err(|e| EngineError::Message(e.to_string()))?;
            let recorded = measured_scan_ms.load(Ordering::Acquire);
            if windows_attachment_check && recorded != u64::MAX {
                task.health.security_scan(recorded);
                self.set_finalizing_phase(task, None, Some(recorded)).await;
            }
            match outcome? {
                Some(verified) => Some(verified),
                None if !scan_ran.load(Ordering::Acquire) => None,
                None => {
                    // Oplock broke during mark/scan: mandatory full SHA-256 disk verification.
                    let path = temp_path.clone();
                    let hash_cancel = cancel.clone();
                    let manifest = manifest_bytes.clone();
                    let hashes = complete_hashes.clone();
                    let expected = expected_sha256.clone();
                    let fallback_id = scan_identity.clone();
                    Some(
                        transfer_span!(
                            task.trace.as_deref(),
                            Verify,
                            tokio::task::spawn_blocking(move || {
                                verify_scanned_publication(
                                    &path,
                                    &fallback_id,
                                    total,
                                    &manifest,
                                    hashes,
                                    expected.as_deref(),
                                    &hash_cancel,
                                )
                            })
                            .await
                        )
                        .map_err(|e| EngineError::Message(e.to_string()))??,
                    )
                }
            }
        } else {
            drop(exclusive_stage.take());
            None
        };
        #[cfg(not(windows))]
        let exclusive_verified: Option<VerifiedPublication> = None;
        #[cfg(windows)]
        let overlapping = if exclusive_verified.is_none()
            && windows_attachment_check
            && total >= 1024 * 1024
            && {
                let enabled = true;
                #[cfg(feature = "test-tools")]
                let enabled = enabled
                    && !(task.trace.is_some()
                        && std::env::var("FETCHRAIL_TEST_SCAN_OVERLAP")
                            .is_ok_and(|value| value == "0"));
                enabled
            } {
            let path = temp_path.clone();
            let identity = scan_identity.clone();
            let manifest = manifest_bytes.clone();
            let hashes = complete_hashes.clone();
            let expected = expected_sha256.clone();
            let token = cancel.clone();
            let url = attachment_source_url.clone();
            let name = desired_name.to_owned();
            let runtime = tokio::runtime::Handle::current();
            let scan_health = task.health.clone();
            let scan_elapsed = measured_scan_ms.clone();
            #[cfg(feature = "test-tools")]
            let scan_trace = task.trace.clone();
            let result = transfer_span!(
                task.trace.as_deref(),
                ScanOverlap,
                tokio::task::spawn_blocking(move || {
                    verify_during_attachment(
                        &path,
                        &identity,
                        total,
                        &manifest,
                        hashes,
                        expected.as_deref(),
                        &token,
                        Some(scan_health.as_ref()),
                        #[cfg(feature = "test-tools")]
                        scan_trace.clone(),
                        || {
                            let started = Instant::now();
                            let outcome = runtime.block_on(crate::platform::mark_download(
                                &path,
                                &url,
                                &name,
                                true,
                                &token,
                                Some(scan_health.clone()),
                                #[cfg(feature = "test-tools")]
                                scan_trace,
                            ));
                            let elapsed_ms = crate::health::ms(started.elapsed());
                            scan_elapsed.store(elapsed_ms, Ordering::Release);
                            outcome
                        },
                    )
                })
                .await
            )
            .map_err(|error| EngineError::Message(error.to_string()))??;
            let recorded = measured_scan_ms.load(Ordering::Acquire);
            if recorded != u64::MAX {
                task.health.security_scan(recorded);
                self.set_finalizing_phase(task, None, Some(recorded)).await;
            } else if result.is_some() {
                self.set_finalizing_phase(task, None, None).await;
            }
            result
        } else {
            None
        };
        #[cfg(not(windows))]
        let overlapping: Option<VerifiedPublication> = None;
        let verified = if let Some(verified) = exclusive_verified.or(overlapping) {
            verified
        } else {
            #[cfg(windows)]
            {
                let scan_started = Instant::now();
                let outcome = transfer_span!(
                    task.trace.as_deref(),
                    Attachment,
                    crate::platform::mark_download(
                        &temp_path,
                        &attachment_source_url,
                        desired_name,
                        windows_attachment_check,
                        cancel,
                        Some(task.health.clone()),
                        #[cfg(feature = "test-tools")]
                        task.trace.clone(),
                    )
                    .await
                );
                if windows_attachment_check {
                    let scan_ms = crate::health::ms(scan_started.elapsed());
                    task.health.security_scan(scan_ms);
                    self.set_finalizing_phase(task, None, Some(scan_ms)).await;
                }
                outcome?;
            }
            task.check_stopped(cancel)?;
            let path = temp_path.clone();
            let hash_cancel = cancel.clone();
            #[cfg(feature = "test-tools")]
            if let Some(trace) = &task.trace {
                trace.phase(trace::Phase::Verify);
            }
            transfer_span!(
                task.trace.as_deref(),
                Verify,
                tokio::task::spawn_blocking(move || {
                    verify_scanned_publication(
                        &path,
                        &scan_identity,
                        total,
                        &manifest_bytes,
                        complete_hashes,
                        expected_sha256.as_deref(),
                        &hash_cancel,
                    )
                })
                .await
            )
            .map_err(|e| EngineError::Message(e.to_string()))??
        };
        for _ in 0..1000 {
            task.check_stopped(cancel)?;
            let destination = unique_destination(parent, desired_name).await;
            let _dispatch = {
                let _span = task.health.guard(crate::health::Phase::DispatchLock);
                self.dispatch_lock.lock().await
            };
            let _lock = {
                let _span = task.health.guard(crate::health::Phase::CatalogLock);
                self.persist_lock.lock().await
            };
            task.check_stopped(cancel)?;
            self.check_torrent_path(&destination)
                .await
                .map_err(EngineError::Message)?;
            let mut journal = PublicationJournal {
                version: if verified.range_sha256.is_empty() {
                    1
                } else {
                    2
                },
                id: record.id,
                destination: destination.clone(),
                total,
                manifest_sha256: fingerprint.clone(),
                sha256: verified.sha256.clone(),
                range_sha256: verified.range_sha256.clone(),
                identity: verified.identity.clone(),
                published: false,
            };
            transfer_span!(
                task.trace.as_deref(),
                Journal,
                write_staging_json(&part_dir.join("publication.json"), &journal).await
            )?;
            let from = temp_path.clone();
            let to = destination.clone();
            let publishing_file = verified.file.try_clone()?;
            let publish_health = task.health.clone();
            #[cfg(feature = "test-tools")]
            let publish_trace = task.trace.clone();
            #[cfg(feature = "test-tools")]
            if let Some(trace) = &task.trace {
                trace.phase(trace::Phase::Publish);
            }
            match transfer_span!(
                task.trace.as_deref(),
                Publish,
                tokio::task::spawn_blocking(move || {
                    crate::platform::publish_verified_noreplace(
                        &publishing_file,
                        &from,
                        &to,
                        Some(publish_health.as_ref()),
                        #[cfg(feature = "test-tools")]
                        publish_trace.as_deref(),
                    )
                })
                .await
            )
            .map_err(|e| EngineError::Message(e.to_string()))?
            {
                Ok(()) => {
                    journal.published = true;
                    transfer_span!(
                        task.trace.as_deref(),
                        Journal,
                        write_staging_json(&part_dir.join("publication.json"), &journal).await
                    )?;
                    return Ok((destination, verified.file));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    task.health.cause(crate::health::Cause::PublishConflict);
                    continue;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(EngineError::Message(
            "Too many destination filename collisions. Choose another name and resume.".into(),
        ))
    }

    async fn handle_run_error(&self, task: &Arc<DownloadTask>, error: EngineError) {
        let error = if matches!(&error, EngineError::Io(io) if io.kind() == std::io::ErrorKind::Interrupted)
            && task.cancel_token.lock().unwrap().is_cancelled()
        {
            EngineError::Cancelled
        } else {
            error
        };
        task.health
            .cause(error.health_cause(task.health.failed_phase()));
        let snapshot = {
            let mut record = task.record.write().await;
            if record.status == DownloadStatus::Queued && matches!(error, EngineError::Cancelled) {
                return;
            }
            record.extra.remove("finalizingPhase");
            if task.cancelled.load(Ordering::Acquire) {
                record.status = DownloadStatus::Cancelled;
                record.error = None;
                record.finished_at = Some(Utc::now());
            } else if task.paused.load(Ordering::Acquire) {
                record.status = DownloadStatus::Paused;
                record.error = None;
            } else {
                record.status = DownloadStatus::Failed;
                let (category, transient) = failure_category(&error);
                record
                    .extra
                    .insert("failureCategory".into(), json!(category));
                record.error = Some(match category {
                    "auth_required" => "Link expired or authentication is required. Update the download link, then resume.".into(),
                    "disk_full" => "Download storage is full. Free space, then retry.".into(),
                    "permission_denied" => "Cannot write download storage. Choose a writable folder or unlock the file, then retry.".into(),
                    "checksum_failed" if !task.mirror_urls.lock().unwrap().is_empty() =>
                        "Downloaded bytes did not match the trusted SHA-256. No unverified file was published.".into(),
                    "resource_changed" if !task.mirror_urls.lock().unwrap().is_empty() =>
                        "A mirror changed its representation or byte ranges. No unverified file was published.".into(),
                    _ if !task.mirror_urls.lock().unwrap().is_empty() =>
                        "Multi-mirror transfer failed. Check mirror availability and retry; private source URLs are withheld.".into(),
                    _ => error.to_string(),
                });
                record.finished_at = Some(Utc::now());
                let attempts = record
                    .extra
                    .get("retryAttempts")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let enabled = record
                    .extra
                    .get("autoRetry")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let delay = match error {
                    EngineError::RetryAfter { delay, .. } => delay.max(Duration::from_secs(10)),
                    _ => Duration::from_secs(10u64 << attempts.min(5)),
                };
                if transient && enabled && attempts < 6 && delay <= Duration::from_secs(600) {
                    let next = Utc::now() + chrono::Duration::from_std(delay).unwrap_or_default();
                    record.status = DownloadStatus::Scheduled;
                    record.scheduled_for = Some(next);
                    record.extra.insert("nextRetryAt".into(), json!(next));
                    record
                        .extra
                        .insert("retryAttempts".into(), json!(attempts + 1));
                    record.finished_at = None;
                }
            }
            record.speed_bps = 0;
            record.eta_seconds = None;
            record.clone()
        };
        self.emit_record(&snapshot);
    }

    #[cfg(windows)]
    async fn set_finalizing_phase(
        &self,
        task: &Arc<DownloadTask>,
        phase: Option<&str>,
        security_scan_ms: Option<u64>,
    ) {
        let snapshot = {
            let mut record = task.record.write().await;
            match phase {
                Some(phase) => {
                    record.extra.insert("finalizingPhase".into(), json!(phase));
                }
                None => {
                    record.extra.remove("finalizingPhase");
                }
            }
            if let Some(ms) = security_scan_ms {
                record.extra.insert("securityScanMs".into(), json!(ms));
            }
            record.clone()
        };
        self.emit_record(&snapshot);
    }

    async fn set_status(
        &self,
        task: &Arc<DownloadTask>,
        cancel: &CancellationToken,
        status: DownloadStatus,
        error: Option<String>,
    ) -> EngineResult<()> {
        let snapshot = {
            let mut record = task.record.write().await;
            task.check_stopped(cancel)?;
            if status != DownloadStatus::Merging {
                record.extra.remove("finalizingPhase");
            }
            if matches!(
                status,
                DownloadStatus::Connecting | DownloadStatus::Downloading
            ) {
                record.extra.remove("securityScanMs");
            }
            record.status = status;
            record.merged_bytes = 0;
            record.speed_bps = 0;
            record.eta_seconds = None;
            record.error = error;
            record.clone()
        };
        self.persist_records().await?;
        self.emit_record(&snapshot);
        Ok(())
    }

    async fn task(&self, id: Uuid) -> Result<Arc<DownloadTask>, String> {
        self.tasks
            .read()
            .await
            .get(&id)
            .cloned()
            .ok_or_else(|| "Download not found.".to_string())
    }

    async fn canonical_queue_name(&self, name: &str) -> Option<String> {
        self.queues
            .read()
            .await
            .iter()
            .find(|queue| queue.name.eq_ignore_ascii_case(name.trim()))
            .map(|queue| queue.name.clone())
    }

    async fn persist_records(&self) -> EngineResult<()> {
        let _lock = self.persist_lock.lock().await;
        self.persist_records_locked().await
    }

    async fn persist_and_acknowledge_records(&self) -> EngineResult<()> {
        let _lock = self.persist_lock.lock().await;
        self.persist_records_excluding_locked_inner(None, true)
            .await
    }

    async fn acknowledge_catalog(&self) -> EngineResult<()> {
        let _lock = self.persist_lock.lock().await;
        let path = self.data_dir.join(STATE_FILE);
        tokio::task::spawn_blocking(move || {
            crate::state_store::acknowledge::<Vec<StoredDownload>>(&path)
        })
        .await
        .map_err(|e| EngineError::Message(e.to_string()))?
        .map_err(EngineError::Message)
    }

    async fn persist_records_locked(&self) -> EngineResult<()> {
        self.persist_records_excluding_locked(None).await
    }

    async fn persist_records_excluding_locked(&self, exclude: Option<Uuid>) -> EngineResult<()> {
        self.persist_records_excluding_locked_inner(exclude, false)
            .await
    }

    async fn persist_records_excluding_locked_inner(
        &self,
        exclude: Option<Uuid>,
        acknowledge: bool,
    ) -> EngineResult<()> {
        let tasks = self
            .tasks
            .read()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut records = Vec::with_capacity(tasks.len());
        let mut observations = Vec::new();
        for task in tasks {
            let record = task.record.read().await.clone();
            if Some(record.id) == exclude {
                continue;
            }
            let request_context = if record.status == DownloadStatus::Completed || !cfg!(windows) {
                None
            } else {
                task.request_context.clone()
            };
            if task.quality_sample.lock().unwrap().is_some() {
                observations.push((task.clone(), record.clone()));
            }
            records.push(StoredDownload {
                torrent_priorities: record.torrent.as_ref().map(|t| t.priorities.clone()),
                record,
                request_context,
                browser_verification: task.browser_verification.lock().unwrap().clone(),
                mirror_urls: task
                    .mirror_urls
                    .lock()
                    .unwrap()
                    .iter()
                    .map(Url::to_string)
                    .collect(),
                staging_dir: task.staging_dir.lock().unwrap().clone(),
            });
        }
        records.sort_by_key(|task| task.record.created_at);
        if acknowledge {
            write_and_acknowledge_catalog_atomic(&self.data_dir.join(STATE_FILE), records).await?;
        } else {
            write_catalog_atomic(&self.data_dir.join(STATE_FILE), records).await?;
        }
        for (task, record) in observations {
            self.observe_quality(&task, &record);
        }
        Ok(())
    }

    async fn persist_settings(&self) -> EngineResult<()> {
        let _lock = self.persist_lock.lock().await;
        let settings = self.settings.read().await.clone();
        write_settings_atomic(&self.data_dir.join(SETTINGS_FILE), &settings).await
    }

    async fn persist_queues(&self) -> EngineResult<()> {
        let _lock = self.persist_lock.lock().await;
        let queues = self.queues.read().await.clone();
        write_catalog_atomic(&self.data_dir.join(QUEUES_FILE), queues).await
    }

    async fn register_analytics(&self, record: &DownloadRecord) {
        if let Ok(task) = self.task(record.id).await {
            task.health.accepted();
            task.health.activity(activity(record));
            if !supports_remote_analytics(record) {
                return;
            }
            if let Some(sample) = task.quality_sample.lock().unwrap().as_mut() {
                self.analytics
                    .quality
                    .added(sample, record.torrent.is_some());
            }
            if let Some(sample) = task.analytics_sample.lock().unwrap().as_mut() {
                self.analytics.added(
                    sample,
                    record.torrent.is_some(),
                    record.scheduled_for.is_some(),
                    record.queue != "Default",
                    record.extra.contains_key("handoffId"),
                );
            }
        }
    }

    fn observe_quality(&self, task: &DownloadTask, record: &DownloadRecord) {
        if !supports_remote_analytics(record) {
            return;
        }
        use crate::quality::Outcome;
        let outcome = match record.status {
            DownloadStatus::Completed | DownloadStatus::Seeding
                if record.torrent.as_ref().is_some_and(|t| t.selected_ready) =>
            {
                Outcome::TorrentSelectedReady
            }
            DownloadStatus::Completed | DownloadStatus::Seeding if record.torrent.is_some() => {
                return
            }
            DownloadStatus::Completed => Outcome::HttpDurable,
            DownloadStatus::Failed => Outcome::Failed,
            DownloadStatus::Cancelled => Outcome::Cancelled,
            _ => return,
        };
        let mut sample = task.quality_sample.lock().unwrap();
        if let Some(observation) = sample.as_mut() {
            if !self.analytics.quality.eligible(observation) {
                *sample = None;
                return;
            }
            self.analytics.quality.outcome(
                observation,
                record.torrent.is_some(),
                outcome,
                record.total_bytes,
                &task.health.snapshot(record.torrent.is_some()),
            );
            if !self.analytics.quality.eligible(observation) {
                *sample = None;
            }
        }
    }

    pub fn recent_operation_health(&self) -> Vec<crate::health::Report> {
        self.operation_health
            .cases()
            .into_iter()
            .rev()
            .map(|case| case.report)
            .collect()
    }
    pub async fn download_health(&self, id: Uuid) -> Result<crate::health::Report, String> {
        let task = self.task(id).await?;
        let torrent = task.record.read().await.torrent.is_some();
        let mut report = task.health.snapshot(torrent);
        report.file_limit_bps = Some(task.record.read().await.speed_limit_bps);
        report.global_limit_bps = Some(self.settings.read().await.speed_limit_bps);
        Ok(report)
    }
    pub async fn clear_download_health(&self, id: Uuid) -> Result<(), String> {
        self.task(id).await?.health.clear();
        Ok(())
    }
    pub fn quality_preview(&self) -> Option<crate::quality::Report> {
        self.analytics.quality.preview()
    }

    pub fn quality_delivery_status(&self) -> crate::quality::DeliveryStatus {
        self.analytics.quality.delivery_status()
    }

    fn observe_analytics(&self, task: &DownloadTask, record: &DownloadRecord) {
        if !supports_remote_analytics(record) {
            return;
        }
        let outcome = match record.status {
            DownloadStatus::Completed | DownloadStatus::Seeding => "completed",
            DownloadStatus::Failed => "failed",
            DownloadStatus::Cancelled => "cancelled",
            _ => return,
        };
        if let Some(sample) = task.analytics_sample.lock().unwrap().as_mut() {
            self.analytics.outcome(
                sample,
                record.torrent.is_some(),
                outcome,
                record.downloaded_bytes,
            );
        }
    }

    fn emit_record(&self, record: &DownloadRecord) {
        if let Ok(tasks) = self.tasks.try_read() {
            if let Some(task) = tasks.get(&record.id) {
                task.health.activity(activity(record));
                self.observe_analytics(task, record);
            }
        }
        let mut events = self.dirty_progress.lock().unwrap();
        events.structural(record);
        let _ = self.app.emit(DOWNLOAD_EVENT, record.clone().public_view());
    }

    fn emit_progress(&self, record: &DownloadRecord) {
        self.dirty_progress.lock().unwrap().progress(record);
    }

    fn emit_removed(&self, id: Uuid) {
        let mut progress = self.dirty_progress.lock().unwrap();
        progress.dirty.remove(&id);
        progress.status.remove(&id);
        let _ = self.app.emit(REMOVED_EVENT, id);
    }

    /// Parts stage beside the file, so its drive holds the bytes and the
    /// finished file is a link or a rename, never a copy. Parts saved elsewhere
    /// (an older build's app data folder, or the folder a paused download was
    /// moved from) follow the file first.
    async fn stage_beside_file(
        &self,
        task: &DownloadTask,
        cancel: &CancellationToken,
    ) -> EngineResult<()> {
        let (id, destination) = {
            let record = task.record.read().await;
            if record.torrent.is_some() {
                return Ok(());
            }
            (record.id, PathBuf::from(&record.destination))
        };
        let Some(folder) = destination.parent() else {
            return Ok(());
        };
        let part_dir = self.part_dir(task, id);
        let wanted = folder.join(format!(".fetchrail-{id}"));
        if part_dir != wanted
            && !fs::try_exists(part_dir.join("publication.json"))
                .await
                .unwrap_or(true)
        {
            let moved = crate::staging::relocate(&part_dir, &wanted, cancel)
                .await
                .map_err(|error| {
                    if cancel.is_cancelled() {
                        EngineError::Cancelled
                    } else {
                        EngineError::Message(format!(
                            "Could not move this download's saved parts beside its file: {error}"
                        ))
                    }
                })?;
            *task.staging_dir.lock().unwrap() = Some(wanted.clone());
            if moved {
                self.persist_and_acknowledge_records().await?;
                let _ = fs::remove_dir_all(&part_dir).await;
            }
        }
        Ok(restore_moved_stage(&self.part_dir(task, id), id).await?)
    }

    fn part_dir(&self, task: &DownloadTask, id: Uuid) -> PathBuf {
        task.staging_dir
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| self.parts_dir.join(id.to_string()))
    }
}

impl DownloadManager {
    pub fn resume_dispatch(&self) {
        if !self.closing.load(Ordering::Acquire) {
            self.dispatch_suspended.store(false, Ordering::Release);
            self.dispatch_wake.notify_one();
        }
    }

    #[cfg(target_os = "linux")]
    pub async fn suspend_transfers(&self) -> Vec<Uuid> {
        self.dispatch_suspended.store(true, Ordering::Release);
        let _dispatch = self.dispatch_lock.lock().await;
        let mut paused = Vec::new();
        for record in self
            .list()
            .await
            .into_iter()
            .filter(|r| r.status.is_active() && r.status != DownloadStatus::Merging)
        {
            if self.pause_inner(record.id).await.is_ok() {
                paused.push(record.id);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let tasks = self.tasks.read().await;
            if !paused.iter().any(|id| {
                tasks
                    .get(id)
                    .is_some_and(|task| task.running.load(Ordering::Acquire))
            }) {
                break;
            }
            drop(tasks);
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let _ = self
            .torrent_engine
            .call(json!({"op":"checkpoint", "wait":true}))
            .await;
        let _ = self.persist_records().await;
        paused
    }

    #[cfg(target_os = "linux")]
    pub async fn resume_after_suspend(self: &Arc<Self>, ids: Vec<Uuid>) {
        for id in ids {
            if self
                .get_download(id)
                .await
                .is_ok_and(|r| r.status == DownloadStatus::Paused)
            {
                let _ = self.resume(id).await;
            }
        }
        self.resume_dispatch();
    }
}

/// The settings as they were last saved, read without starting the engine: setup shows them
/// before the app runs.
#[cfg(windows)]
pub(crate) fn saved_settings() -> Option<DownloadSettings> {
    let path = crate::platform::app_data_dir().ok()?.join(SETTINGS_FILE);
    let saved = crate::state_store::read::<DownloadSettings>(&path)
        .or_else(|_| {
            crate::state_store::read::<DownloadSettings>(&path.with_extension("json.backup"))
        })
        .ok()?;
    Some(saved.normalized())
}

fn apply_privacy_receipts(settings: &mut DownloadSettings, data_dir: &Path) {
    // v1 keeps legacy grants; new scopes require matching authoritative local receipts.
    let receipt =
        crate::state_store::read::<crate::quality::Consent>(&data_dir.join("quality-consent.json"))
            .unwrap_or_default();
    if !receipt.active() || receipt.decided_at != settings.quality_consent.decided_at {
        settings.quality_consent.enabled = false;
    }
    if data_dir.join("analytics-consent.json").exists() {
        let receipt = crate::state_store::read::<crate::analytics::Consent>(
            &data_dir.join("analytics-consent.json"),
        )
        .unwrap_or_default();
        if !receipt.active() {
            settings.analytics_consent = receipt;
        }
        // A receipt cannot turn a failed main-settings grant into a silent opt-in.
        // Existing valid v1 settings are retained only when the receipt also permits them.
    }
    settings.local_crash_history &=
        crate::state_store::read::<bool>(&data_dir.join("local-history-choice.json"))
            .unwrap_or(false);
}

async fn persist_quality_choice(
    settings_lock: &RwLock<DownloadSettings>,
    quality: &crate::quality::Quality,
    path: &Path,
    enabled: bool,
) -> Result<DownloadSettings, String> {
    let mut settings = settings_lock.read().await.clone();
    let choice = crate::quality::Consent::choice(enabled);
    if !enabled {
        quality.configure(&choice);
    }
    settings.quality_consent = choice.clone();
    let receipt = path.with_file_name("quality-consent.json");
    let saved = async {
        write_json_atomic(&receipt, &choice).await?;
        write_settings_atomic(path, &settings).await
    }
    .await;
    if saved.is_err() {
        settings.quality_consent.enabled = false;
        quality.configure(&settings.quality_consent);
        *settings_lock.write().await = settings.clone();
        return Err("Could not save reliability privacy choice. Reliability analytics is off for this run. Retry withdrawal before restart if storage was inaccessible.".into());
    }
    *settings_lock.write().await = settings.clone();
    quality.configure(&choice);
    Ok(settings)
}

async fn persist_analytics_choice(
    settings_lock: &RwLock<DownloadSettings>,
    analytics: &crate::analytics::Analytics,
    path: &Path,
    enabled: bool,
) -> Result<DownloadSettings, String> {
    let mut settings = settings_lock.read().await.clone();
    let previous_consent = settings.analytics_consent.clone();
    settings.analytics_consent = crate::analytics::Consent::choice(enabled);
    // Stop collection and cancel a pending request immediately on withdrawal.
    if !enabled {
        analytics.configure(&settings.analytics_consent);
    }
    let result = async {
        write_json_atomic(
            &path.with_file_name("analytics-consent.json"),
            &settings.analytics_consent,
        )
        .await?;
        write_settings_atomic(path, &settings).await
    }
    .await;
    if let Err(error) = result {
        settings.analytics_consent = previous_consent;
        settings.analytics_consent.enabled = false;
        analytics.configure(&settings.analytics_consent);
        *settings_lock.write().await = settings.clone();
        return Err(format!("Could not save privacy choice: {error}. Analytics is off for this run; an earlier saved choice may return after restart. Please retry."));
    }
    *settings_lock.write().await = settings.clone();
    analytics.configure(&settings.analytics_consent);
    Ok(settings)
}

fn activity(record: &DownloadRecord) -> crate::health::Activity {
    use crate::health::Activity as A;
    match record.status {
        DownloadStatus::Queued => A::Queued,
        DownloadStatus::Scheduled if record.extra.contains_key("nextRetryAt") => A::Backoff,
        DownloadStatus::Scheduled => A::Scheduled,
        DownloadStatus::Paused => A::Paused,
        DownloadStatus::Merging => A::Finalizing,
        DownloadStatus::Completed => A::Complete,
        DownloadStatus::Failed => A::Failed,
        DownloadStatus::Cancelled => A::Cancelled,
        DownloadStatus::Metadata => A::TorrentMetadata,
        DownloadStatus::Checking => A::TorrentChecking,
        DownloadStatus::Seeding => A::TorrentSeeding,
        _ => A::Transferring,
    }
}

fn default_settings(download_dir: &Path) -> DownloadSettings {
    DownloadSettings {
        analytics_consent: Default::default(),
        quality_consent: Default::default(),
        local_crash_history: false,
        extra: Default::default(),
        torrent: Default::default(),
        speed_limit_bps: 0,
        max_requests_per_origin: 32,
        network_proxy: Default::default(),
        default_download_dir: download_dir.to_string_lossy().to_string(),
        max_concurrent_downloads: 3,
        connections_per_download: 8,
        performance_auto: false,
        min_segment_size_mb: 4,
        windows_attachment_check: true,
        launch_on_start: false,
        clipboard_monitoring: false,
        auto_extract_zip: false,
        auto_extract_since: None,
        minimize_to_tray: true,
        theme: Default::default(),
        accent: Default::default(),
        categories: default_categories(),
        sort_into_category_folders: true,
        auto_update: true,
        delete_files_on_remove: None,
        progress_details: false,
    }
}

fn download_budgets(limit: u64, http: bool, torrent: bool) -> (u64, u64) {
    if limit == 0 {
        return (0, 0);
    }
    match (http, torrent) {
        (true, true) => {
            let native = (limit / 2).max(1);
            (limit.saturating_sub(native).max(1), native)
        }
        (false, true) => (1, limit),
        _ => (limit, 1),
    }
}

fn rebalance_download_budgets(limit: u64, current: (u64, u64), rates: (u64, u64)) -> (u64, u64) {
    // Reclaim unused capacity gradually, retaining a probe allocation for a stalled engine.
    let floor = (limit / 10).max(1);
    let step = (limit / 10).max(1);
    let saturated = |rate: u64, budget: u64| rate as f64 >= budget as f64 * 0.8;
    let http = match (saturated(rates.0, current.0), saturated(rates.1, current.1)) {
        (true, false) => current
            .0
            .saturating_add(step)
            .min(limit.saturating_sub(floor)),
        (false, true) => current.0.saturating_sub(step).max(floor),
        _ => current.0,
    };
    (http, limit.saturating_sub(http))
}

async fn validate_torrent_destination(
    root: &Path,
    metadata: &TorrentMetadata,
    allow_existing: bool,
) -> Result<(), String> {
    let root = root.to_path_buf();
    let metadata = metadata.clone();
    tokio::task::spawn_blocking(move || {
        validate_torrent_destination_blocking(&root, &metadata, allow_existing)
    })
    .await
    .map_err(|e| e.to_string())?
}

fn validate_torrent_destination_blocking(
    root: &Path,
    metadata: &TorrentMetadata,
    allow_existing: bool,
) -> Result<(), String> {
    fn reparse(path: &Path) -> Result<bool, String> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if meta.file_attributes() & 0x400 != 0 {
                        return Ok(true);
                    }
                }
                Ok(meta.file_type().is_symlink())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.to_string()),
        }
    }
    if root
        .ancestors()
        .any(|ancestor| reparse(ancestor).unwrap_or(true))
    {
        return Err("Destination is a symlink or reparse point. Choose its real folder.".into());
    }
    for file in &metadata.files {
        let path = Path::new(&file.path);
        if path.is_absolute()
            || path
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err("Torrent contains an unsafe file path.".into());
        }
        let mut current = root.to_path_buf();
        for part in path.components() {
            #[cfg(windows)]
            if let std::path::Component::Normal(name) = part {
                let name = name.to_string_lossy();
                if sanitize_filename::sanitize(name.as_ref()) != name {
                    return Err("Torrent contains a reserved or aliased Windows filename.".into());
                }
            }
            current.push(part.as_os_str());
            if reparse(&current)? {
                return Err(format!(
                    "Torrent destination contains a reparse point: {}",
                    file.path
                ));
            }
        }
        if current.is_dir() {
            return Err(format!(
                "A directory occupies the torrent file path: {}",
                file.path
            ));
        }
        if !allow_existing && current.exists() {
            return Err(format!(
                "A file already exists at {}. Choose another folder to prevent overwriting it.",
                file.path
            ));
        }
    }
    Ok(())
}

fn storage_path_key(path: &Path) -> String {
    let path = path
        .to_string_lossy()
        .replace("\\\\?\\", "")
        .replace('\\', "/");
    #[cfg(windows)]
    return path.to_lowercase();
    #[cfg(not(windows))]
    path
}

fn context_headers(context: Option<&BrowserRequestContext>) -> EngineResult<HeaderMap> {
    let mut headers = HeaderMap::new();
    if let Some(context) = context {
        for (name, value) in [
            (header::COOKIE, context.cookie.as_deref()),
            (header::AUTHORIZATION, context.authorization.as_deref()),
            (header::REFERER, context.referer.as_deref()),
            (header::USER_AGENT, context.user_agent.as_deref()),
            (header::ORIGIN, context.origin.as_deref()),
        ] {
            if let Some(value) = value {
                if value.len() > 16 * 1024 {
                    return Err(EngineError::Message("Browser header is too long.".into()));
                }
                let mut value = header::HeaderValue::from_str(value)
                    .map_err(|_| EngineError::Message("Invalid browser request header.".into()))?;
                value.set_sensitive(true);
                headers.insert(name, value);
            }
        }
    }
    Ok(headers)
}

fn normalize_browser_mime(raw: &str) -> String {
    let base = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "application/x-zip-compressed"
        | "application/zip-compressed"
        | "application/x-zip"
        | "application/x-compressed" => "application/zip".into(),
        "application/x-rar-compressed" | "application/x-rar" | "application/rar" => {
            "application/vnd.rar".into()
        }
        "application/x-7z-compressed" | "application/7z" | "application/x-7z" => {
            "application/x-7z-compressed".into()
        }
        "application/x-gzip"
        | "application/x-gunzip"
        | "application/gzipped"
        | "application/x-gtar"
        | "application/x-tgz" => "application/gzip".into(),
        "application/x-bzip" | "application/x-bzip2" => "application/bzip2".into(),
        "application/x-xz" => "application/xz".into(),
        "application/x-zstd" => "application/zstd".into(),
        "application/x-tar" => "application/tar".into(),
        "application/x-msdos-program"
        | "application/vnd.microsoft.portable-executable"
        | "application/x-dosexec"
        | "application/x-exe"
        | "application/dos-exe"
        | "application/exe"
        | "application/x-winexe"
        | "application/x-msi"
        | "application/msi"
        | "application/x-ole-storage" => "application/x-msdownload".into(),
        "application/x-iso9660-image"
        | "application/iso-image"
        | "application/x-cd-image"
        | "application/x-raw-disk-image" => "application/x-iso9660-image".into(),
        "application/x-apple-diskimage" | "application/x-dmg" => {
            "application/x-apple-diskimage".into()
        }
        "audio/mp3" | "audio/x-mp3" => "audio/mpeg".into(),
        "image/jpg" => "image/jpeg".into(),
        "application/x-pdf" => "application/pdf".into(),
        "video/x-m4v" => "video/mp4".into(),
        "audio/x-m4a" | "audio/mp4a-latm" => "audio/mp4".into(),
        "text/javascript" | "application/x-javascript" => "application/javascript".into(),
        "application/x-json" => "application/json".into(),
        "text/xml" | "application/x-xml" => "application/xml".into(),
        "text/x-yaml" | "application/x-yaml" => "text/yaml".into(),
        "application/x-csv" | "text/x-csv" => "text/csv".into(),
        "application/x-debian-package" => "application/vnd.debian.binary-package".into(),
        "application/x-redhat-package-manager" => "application/x-rpm".into(),
        _ => base,
    }
}

fn is_generic_binary_mime(mime: &str) -> bool {
    matches!(
        mime,
        "application/octet-stream"
            | "binary/octet-stream"
            | "application/force-download"
            | "application/download"
            | "application/x-download"
            | "application/unknown"
    )
}

fn is_html_mime(mime: &str) -> bool {
    matches!(mime, "text/html" | "application/xhtml+xml")
}

fn is_zip_container_mime(mime: &str) -> bool {
    mime == "application/zip"
        || mime.ends_with("+zip")
        || matches!(
            mime,
            "application/java-archive"
                | "application/vnd.android.package-archive"
                | "application/x-xpinstall"
        )
        || mime.starts_with("application/vnd.openxmlformats-officedocument.")
}

pub(crate) fn browser_mime_compatible(expected: &str, actual: Option<&str>) -> bool {
    let expected = normalize_browser_mime(expected);
    if expected.is_empty() || is_generic_binary_mime(&expected) {
        return true;
    }
    let actual = actual.map(normalize_browser_mime).unwrap_or_default();
    if actual.is_empty() || is_generic_binary_mime(&actual) {
        return !is_html_mime(&expected);
    }
    expected == actual || (is_zip_container_mime(&expected) && is_zip_container_mime(&actual))
}

pub(crate) fn stage_error_code(message: &str) -> &'static str {
    if message == PROMPTS_FULL {
        "PROMPTS_FULL"
    } else if message.contains("requires browser sign-in or site access") {
        "STAGE_AUTH_REQUIRED"
    } else if message.contains("This link opens a web page") {
        "STAGE_HTML_PAGE"
    } else if message.contains("Encoded responses must finish") {
        "STAGE_ENCODED"
    } else if message.contains("different file size")
        || message.contains("different content type")
        || message.contains("file identity changed")
    {
        "STAGE_MISMATCH"
    } else if message.contains("no stable file identity") {
        "STAGE_UNVERIFIABLE"
    } else if message.contains("verification timed out") {
        "STAGE_TIMEOUT"
    } else if message.contains("during verification") {
        "STAGE_HTTP_ERROR"
    } else {
        "ADD_FAILED"
    }
}

fn reject_html_page(headers: &HeaderMap) -> EngineResult<()> {
    validate_transfer_encoding(headers)?;
    let mime = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim();
    let attachment = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("attachment")
        });
    if !attachment
        && (mime.eq_ignore_ascii_case("text/html")
            || mime.eq_ignore_ascii_case("application/xhtml+xml"))
    {
        return Err(EngineError::Message("This link opens a web page. Use the browser companion's Browse download pages mode to complete its download steps.".into()));
    }
    Ok(())
}

fn default_queues() -> Vec<QueueRecord> {
    vec![QueueRecord {
        name: default_queue_name(),
        paused: false,
        starts_at: None,
        stops_at: None,
        weekly_windows: vec![],
    }]
}

fn queue_priority_score(record: &DownloadRecord, now: DateTime<Utc>) -> u8 {
    let requested = record
        .extra
        .get("queuePriority")
        .and_then(|value| value.as_u64())
        .unwrap_or(2)
        .min(4) as u8;
    let age_hours = now
        .signed_duration_since(record.created_at)
        .num_hours()
        .max(0)
        .min(4) as u8;
    requested.saturating_add(age_hours).min(4)
}

fn normalize_queue_name(value: &str) -> Result<String, String> {
    let name = value.trim();
    if name.is_empty() {
        return Err("Queue name cannot be empty.".into());
    }
    if name.chars().count() > 48 {
        return Err("Queue names can be at most 48 characters.".into());
    }
    if name.chars().any(char::is_control) {
        return Err("Queue names cannot contain control characters.".into());
    }
    Ok(name.to_string())
}

fn record_uses_transfer_slot(record: &DownloadRecord) -> bool {
    // Final checks still count as busy work for calibration and disk admission.
    record.torrent.is_some()
        || !matches!(
            record.status,
            DownloadStatus::Merging | DownloadStatus::Completed
        )
}

fn require_committed_handoff(record: &DownloadRecord) -> Result<(), String> {
    if record.extra.contains_key("handoffId")
        && record
            .extra
            .get("handoffCommitted")
            .and_then(|v| v.as_bool())
            != Some(true)
    {
        return Err("Browser ownership is not committed. Use the browser companion to recover or return this file to the browser.".into());
    }
    Ok(())
}

fn record_is_dispatch_ready(
    record: &DownloadRecord,
    paused_queues: &[String],
    now: DateTime<Utc>,
) -> bool {
    if browser_delivery::is_browser_delivery(record)
        || require_committed_handoff(record).is_err()
        || !matches!(
            record.status,
            DownloadStatus::Queued | DownloadStatus::Scheduled
        )
    {
        return false;
    }
    if paused_queues.iter().any(|name| name == &record.queue) {
        return false;
    }
    record.scheduled_for.is_none_or(|when| when <= now)
}

#[cfg(target_os = "windows")]
fn sync_startup_registration(enabled: bool) -> Result<(), String> {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};

    if crate::platform::test_root()?.is_some() {
        return Ok(());
    }

    let current_exe =
        std::env::current_exe().map_err(|error| format!("Could not locate Fetchrail: {error}"))?;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (run_key, _) = hkcu
        .create_subkey(r"Software\Microsoft\Windows\CurrentVersion\Run")
        .map_err(|error| format!("Could not open the Windows startup registry key: {error}"))?;
    if enabled {
        let command = format!("\"{}\" --background", current_exe.to_string_lossy());
        run_key
            .set_value("Fetchrail", &command)
            .map_err(|error| format!("Could not enable launch on startup: {error}"))?;
        let _ = run_key.delete_value("Braid");
    } else {
        for name in ["Fetchrail", "Braid"] {
            match run_key.delete_value(name) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!("Could not disable launch on startup: {error}"));
                }
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn sync_startup_registration(enabled: bool) -> Result<(), String> {
    crate::platform::sync_startup_registration(enabled)
}

async fn read_saved_json<T: serde::de::DeserializeOwned>(path: &Path) -> EngineResult<Option<T>> {
    match fs::read(path).await {
        Ok(bytes) => crate::state_store::decode(&bytes).and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| e.to_string())).map(Some)
            .map_err(|error| EngineError::Message(format!("Saved {} is invalid: {error}. Data was preserved; restore a validated backup from recovery.", path.file_name().unwrap_or_default().to_string_lossy()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn write_catalog_atomic<
    T: serde::Serialize + serde::de::DeserializeOwned + Send + 'static,
>(
    path: &Path,
    value: T,
) -> EngineResult<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || crate::state_store::write(&path, &value))
        .await
        .map_err(|e| EngineError::Message(e.to_string()))?
        .map_err(EngineError::Message)
}

async fn write_and_acknowledge_catalog_atomic<
    T: serde::Serialize + serde::de::DeserializeOwned + Send + 'static,
>(
    path: &Path,
    value: T,
) -> EngineResult<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || crate::state_store::write_and_acknowledge(&path, &value))
        .await
        .map_err(|e| EngineError::Message(e.to_string()))?
        .map_err(EngineError::Message)
}

async fn write_json_atomic<T: serde::Serialize>(path: &Path, value: &T) -> EngineResult<()> {
    write_json_with(path, value, crate::platform::write_private_atomic).await
}

async fn write_staging_json<T: serde::Serialize>(path: &Path, value: &T) -> EngineResult<()> {
    write_json_with(path, value, crate::platform::write_staging_atomic).await
}

async fn write_json_with<T: serde::Serialize>(
    path: &Path,
    value: &T,
    write: fn(&Path, &[u8]) -> std::io::Result<()>,
) -> EngineResult<()> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| EngineError::Message(format!("Could not serialize state: {error}")))?;
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || write(&path, &bytes))
        .await
        .map_err(|e| EngineError::Message(e.to_string()))??;
    Ok(())
}

async fn write_settings_atomic(path: &Path, value: &DownloadSettings) -> EngineResult<()> {
    let path = path.to_owned();
    let value = value.clone();
    tokio::task::spawn_blocking(move || crate::state_store::write_settings(&path, &value))
        .await
        .map_err(|e| EngineError::Message(e.to_string()))?
        .map_err(EngineError::Message)
}

fn safe_file_name(value: &str) -> String {
    let trimmed = value.trim().trim_matches('.');
    let mut sanitized = sanitize_filename::sanitize_with_options(
        trimmed,
        sanitize_filename::Options {
            truncate: false,
            ..Default::default()
        },
    );
    if sanitized.len() > MAX_FILE_NAME_BYTES {
        let extension = short_extension(&sanitized)
            .map(|extension| format!(".{extension}"))
            .unwrap_or_default();
        let mut end = MAX_FILE_NAME_BYTES - extension.len();
        while !sanitized.is_char_boundary(end) {
            end -= 1;
        }
        sanitized = format!(
            "{}{extension}",
            sanitized[..end].trim_end_matches(['.', ' '])
        );
    }
    if sanitized.is_empty() {
        "download".to_string()
    } else {
        sanitized
    }
}

fn owned_assembly_name(candidate: &str, destination: &str, id: Uuid) -> bool {
    if Path::new(candidate).components().count() != 1 {
        return false;
    }
    let suffix = private_assembly_suffix(destination);
    // Older builds used the sanitizer's filename limit without reserving
    // room for the assembly suffix. Recover their exact generated names.
    let legacy = sanitize_filename::sanitize(destination.trim().trim_matches('.'));
    [safe_file_name(destination), legacy]
        .into_iter()
        .any(|name| {
            !name.is_empty()
                && candidate
                    .strip_prefix(&format!(".{name}.{id}."))
                    .and_then(|value| {
                        value
                            .strip_suffix(suffix.as_str())
                            .or_else(|| value.strip_suffix(".fetchrail-part"))
                    })
                    .is_some_and(|nonce| {
                        Uuid::parse_str(nonce).is_ok_and(|id| id.to_string() == nonce)
                    })
        })
}

/// True when the URL ends in a file name with an extension that is not a
/// server script, so a GET-only `Content-Disposition` is unlikely to rename it.
fn names_a_file(url: &Url) -> bool {
    let name = name_from_url(url);
    name.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty()
            && (1..=8).contains(&extension.len())
            && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
            && ![
                "php", "asp", "aspx", "jsp", "cgi", "pl", "py", "do", "action", "htm", "html",
            ]
            .contains(&extension.to_ascii_lowercase().as_str())
    })
}

fn name_from_url(url: &Url) -> String {
    url.path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
        .map(|segment| {
            if remote_transport::is_remote_url(url) {
                percent_encoding::percent_decode_str(segment)
                    .decode_utf8()
                    .map_or_else(
                        |_| safe_file_name(segment),
                        |decoded| safe_file_name(&decoded),
                    )
            } else {
                safe_file_name(segment)
            }
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "download".to_string())
}

fn file_name_from_headers(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(CONTENT_DISPOSITION)?.to_str().ok()?;
    let mut quoted = false;
    let mut escaped = false;
    let mut plain_name = None;
    // Semicolons inside a quoted filename are part of the name.
    for part in value.split(|character| {
        if escaped {
            escaped = false;
        } else if character == '\\' && quoted {
            escaped = true;
        } else if character == '"' {
            quoted = !quoted;
        }
        character == ';' && !quoted
    }) {
        let Some((parameter, name)) = part.trim().split_once('=') else {
            continue;
        };
        let name = name.trim().trim_matches('"');
        if name.is_empty() {
            continue;
        }
        if parameter.trim().eq_ignore_ascii_case("filename*") {
            let mut parts = name.splitn(3, '\'');
            if parts
                .next()
                .is_some_and(|charset| charset.eq_ignore_ascii_case("UTF-8"))
            {
                let _language = parts.next();
                if let Some(encoded) = parts.next() {
                    if let Ok(decoded) = percent_encoding::percent_decode_str(encoded).decode_utf8()
                    {
                        if !decoded.trim().is_empty() {
                            return Some(safe_file_name(&decoded));
                        }
                    }
                }
            }
        } else if parameter.trim().eq_ignore_ascii_case("filename") {
            plain_name = Some(safe_file_name(name));
        }
    }
    plain_name
}

fn content_length_from_headers(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

pub(crate) fn representation_validator(headers: &HeaderMap) -> Option<Validator> {
    strong_etag(headers).or_else(|| {
        let modified = http_date(headers, header::LAST_MODIFIED)?;
        let date = http_date(headers, header::DATE)?;
        if date.signed_duration_since(modified).num_seconds() < 60 {
            return None;
        }
        Some(Validator(
            headers
                .get(header::LAST_MODIFIED)?
                .to_str()
                .ok()?
                .trim()
                .into(),
        ))
    })
}

fn strong_etag_value(raw: &str) -> Option<Validator> {
    let value = raw.trim();
    (value.len() >= 2
        && value.starts_with('"')
        && value.ends_with('"')
        && value.as_bytes()[1..value.len() - 1]
            .iter()
            .all(|b| *b == 0x21 || (0x23..=0x7e).contains(b) || *b >= 0x80))
    .then(|| Validator::from(value))
}

fn strong_etag(headers: &HeaderMap) -> Option<Validator> {
    headers
        .get(header::ETAG)
        .and_then(|value| value.to_str().ok())
        .and_then(strong_etag_value)
}

fn http_date(
    headers: &HeaderMap,
    name: header::HeaderName,
) -> Option<DateTime<chrono::FixedOffset>> {
    DateTime::parse_from_rfc2822(headers.get(name)?.to_str().ok()?.trim()).ok()
}

async fn shared_staging(part_dir: &Path) -> EngineResult<bool> {
    match fs::read(part_dir.join("transfer.json")).await {
        Ok(bytes) => serde_json::from_slice::<PartManifest>(&bytes)
            .map(|manifest| manifest.shared_staging)
            .map_err(|_| {
                EngineError::Message("Transfer checkpoint is damaged. Restart safely.".into())
            }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

// A complete shared stage already has a durable SHA-256 for every disjoint range.
// Reuse those commitments only when all bytes were checkpointed; otherwise the
// existing full-file verification remains mandatory.
async fn completed_shared_hashes(part_dir: &Path, total: u64) -> EngineResult<Option<Vec<String>>> {
    let part_dir = part_dir.to_owned();
    tokio::task::spawn_blocking(move || -> EngineResult<Option<Vec<String>>> {
        let bytes = std::fs::read(part_dir.join("transfer.json"))?;
        let manifest: PartManifest = serde_json::from_slice(&bytes)
            .map_err(|_| EngineError::Message("Transfer checkpoint is damaged.".into()))?;
        if !manifest.shared_staging
            || !manifest.accepts_ranges
            || manifest.validator.is_none()
            || !valid_manifest_ranges(&manifest, total)
            || manifest.final_url_sha256.is_none()
            || manifest.total_bytes != Some(total)
            || manifest.ranges.len() < 2
        {
            return Ok(None);
        }
        let mut hashes = Vec::with_capacity(manifest.ranges.len());
        for (index, range) in manifest.ranges.iter().enumerate() {
            let Some(checkpoint) = part_checkpoint_blocking(&part_dir, index, range.len())? else {
                return Ok(None);
            };
            if checkpoint.bytes != range.len() {
                return Ok(None);
            }
            hashes.push(checkpoint.sha256);
        }
        Ok(Some(hashes))
    })
    .await
    .map_err(|error| EngineError::Message(error.to_string()))?
}

fn part_checkpoint_blocking(
    part_dir: &Path,
    index: usize,
    length: u64,
) -> std::io::Result<Option<PartCheckpoint>> {
    match std::fs::read(part_dir.join(format!("{index}.progress.json"))) {
        Ok(bytes) => Ok(serde_json::from_slice::<PartCheckpoint>(&bytes)
            .ok()
            .filter(|saved| {
                saved.bytes <= length
                    && saved.sha256.len() == 64
                    && saved.sha256.bytes().all(|b| b.is_ascii_hexdigit())
            })),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

async fn part_checkpoint(
    part_dir: &Path,
    index: usize,
    length: u64,
) -> EngineResult<Option<PartCheckpoint>> {
    let part_dir = part_dir.to_owned();
    tokio::task::spawn_blocking(move || part_checkpoint_blocking(&part_dir, index, length))
        .await
        .map_err(|error| EngineError::Message(error.to_string()))?
        .map_err(Into::into)
}

// An HTTP ETag is scoped to one resource, not to arbitrary links. Never carry
// partial bytes to a replacement URL based on size or ETag alone. A trusted
// caller-supplied SHA-256 anchors the complete output; this also rechecks the
// local durable range commitments before changing the manifest's URL scope.
// The final publication still verifies the entire expected SHA-256.
async fn rebind_trusted_source_parts(
    part_dir: &Path,
    probe: &ProbeResult,
    expected_sha256: Option<&str>,
) -> EngineResult<Option<u64>> {
    if !expected_sha256
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        || !probe.accepts_ranges
        || probe.validator.is_none()
        || probe.final_url.is_none()
    {
        return Ok(None);
    }
    let Some(total) = probe.total_bytes else {
        return Ok(None);
    };
    let Some(mut saved) = fs::read(part_dir.join("transfer.json"))
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<PartManifest>(&bytes).ok())
    else {
        return Ok(None);
    };
    if !saved.shared_staging
        || !saved.accepts_ranges
        || saved.validator.is_none()
        || saved.final_url_sha256.is_none()
        || saved.total_bytes != Some(total)
        || !valid_manifest_ranges(&saved, total)
    {
        return Ok(None);
    }
    let stage = part_dir.join("0.part");
    let metadata = match fs::symlink_metadata(&stage).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !metadata.file_type().is_file() || metadata.len() != total {
        return Ok(None);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Ok(None);
        }
    }
    let cancel = CancellationToken::new();
    let mut recovered = 0u64;
    for (index, range) in saved.ranges.iter().enumerate() {
        let Some(checkpoint) = part_checkpoint(part_dir, index, range.len()).await? else {
            continue;
        };
        if checkpoint.bytes == 0 {
            continue;
        }
        let actual =
            crate::staging::prefix_hasher(&stage, range.start, checkpoint.bytes, &cancel).await?;
        if format!("{:x}", actual.finalize()) != checkpoint.sha256 {
            return Ok(None);
        }
        recovered += checkpoint.bytes;
    }
    if recovered == 0 {
        return Ok(None);
    }
    saved.validator = probe.validator.clone();
    saved.final_url_sha256 = probe
        .final_url
        .as_ref()
        .map(|url| format!("{:x}", Sha256::digest(url.as_str().as_bytes())));
    // The atomic manifest update precedes readmission. After a crash, normal
    // resume accepts only this exact new URL and its probed representation.
    write_staging_json(&part_dir.join("transfer.json"), &saved).await?;
    Ok(Some(recovered))
}

async fn prepare_parts(
    part_dir: &Path,
    probe: &ProbeResult,
    ranges: &[ByteRange],
) -> EngineResult<()> {
    if let Ok(bytes) = fs::read(part_dir.join("transfer.json")).await {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if value.get("direct_path").is_some_and(|v| !v.is_null())
                || value.get("committed").is_some()
            {
                return Err(EngineError::Message("This partial transfer belongs to an older local engine. Its bytes were preserved; finish it with that build before upgrading.".into()));
            }
        }
    }
    let stored = fs::read(part_dir.join("transfer.json"))
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<PartManifest>(&bytes).ok());
    let mut manifest = PartManifest {
        total_bytes: probe.total_bytes,
        ranges: ranges.to_vec(),
        validator: probe.validator.clone(),
        version: if ranges.len() > 32 || stored.as_ref().is_some_and(|s| s.version == 2) {
            2
        } else {
            1
        },
        final_url_sha256: probe
            .final_url
            .as_ref()
            .map(|url| format!("{:x}", Sha256::digest(url.as_str().as_bytes()))),
        accepts_ranges: probe.accepts_ranges,
        shared_staging: stored.as_ref().is_some_and(|saved| saved.shared_staging),
    };
    let reusable = probe.accepts_ranges
        && probe.validator.is_some()
        && probe.total_bytes.is_some()
        && stored.as_ref() == Some(&manifest);
    if !reusable {
        // Set incompatible bytes aside until the download finishes or is removed;
        // never stitch different identities.
        let quarantine = part_dir.with_file_name(format!(
            "{}.incompatible-{}",
            part_dir.file_name().unwrap_or_default().to_string_lossy(),
            Uuid::new_v4()
        ));
        match fs::rename(part_dir, quarantine).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        // Keep legacy layouts on resume. New large multipart jobs use one private sparse file.
        manifest.shared_staging = ranges.len() > 1
            && probe.accepts_ranges
            && probe.validator.is_some()
            && probe
                .total_bytes
                .is_some_and(|total| total >= 8 * 1024 * 1024);
    }
    crate::platform::staging_dir(part_dir)?;
    // Merge checkpoints fingerprint the original bytes, including legacy JSON layouts.
    if !reusable {
        write_staging_json(&part_dir.join("transfer.json"), &manifest).await?;
    }
    if let Some(total) = probe.total_bytes {
        let available = crate::platform::available_space(part_dir)?;
        if manifest.shared_staging {
            let path = part_dir.join("0.part");
            match fs::symlink_metadata(&path).await {
                Ok(metadata) if metadata.is_file() && metadata.len() == total => {}
                Ok(_) => {
                    return Err(EngineError::Message(
                        "Shared staging file changed. Restart the download safely.".into(),
                    ))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if available < total {
                        return Err(EngineError::Message(format!("Download storage has {available} bytes available but the remaining parts need {total}. Free space and resume this download.")));
                    }
                    crate::staging::create(&path, total).await?;
                }
                Err(error) => return Err(error.into()),
            }
            let remaining = total.saturating_sub(crate::staging::allocated(&path).await?);
            if crate::platform::available_space(part_dir)? < remaining {
                return Err(EngineError::Message(
                    "Insufficient space for the unwritten staging ranges. Free space and resume."
                        .into(),
                ));
            }
        } else {
            let committed = segment_counters(part_dir, ranges)
                .await?
                .iter()
                .map(|segment| segment.downloaded.load(Ordering::Relaxed))
                .sum::<u64>();
            let remaining = total.saturating_sub(committed);
            if available < remaining {
                return Err(EngineError::Message(format!("Download storage has {available} bytes available but the remaining parts need {remaining}. Free space and resume this download.")));
            }
        }
    }
    Ok(())
}

pub(crate) fn parse_content_range(headers: &HeaderMap) -> Option<(u64, u64, Option<u64>)> {
    let value = headers.get(CONTENT_RANGE)?.to_str().ok()?.trim();
    let value = value.strip_prefix("bytes ")?;
    let (range, total) = value.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.parse().ok()?;
    let end = end.parse().ok()?;
    if end < start {
        return None;
    }
    let total = if total == "*" {
        None
    } else {
        Some(total.parse().ok()?)
    };
    if total.is_some_and(|total| end >= total) {
        return None;
    }
    Some((start, end, total))
}

fn compact_segments(segments: Vec<SegmentProgress>) -> Vec<SegmentProgress> {
    if segments.len() <= 32 {
        return segments;
    }
    segments
        .chunks(segments.len().div_ceil(32))
        .map(|group| SegmentProgress {
            start: group[0].start,
            length: group
                .iter()
                .try_fold(0u64, |total, part| part.length.map(|length| total + length)),
            downloaded_bytes: group.iter().map(|part| part.downloaded_bytes).sum(),
            speed_bps: group.iter().map(|part| part.speed_bps).sum(),
            active: group.iter().any(|part| part.active),
            waiting: group.iter().any(|part| part.waiting),
        })
        .collect()
}

fn valid_manifest_ranges(manifest: &PartManifest, total: u64) -> bool {
    let cap = match manifest.version {
        1 => 32,
        2 => 512,
        _ => return false,
    };
    !manifest.ranges.is_empty()
        && manifest.ranges.len() <= cap
        && manifest.ranges == split_ranges(total, manifest.ranges.len())
}

fn supports_remote_analytics(record: &DownloadRecord) -> bool {
    // The disclosed remote vocabulary describes HTTP and torrents only. Other
    // transports retain local diagnostics without being counted as HTTP.
    record.torrent.is_some()
        || Url::parse(&record.url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

fn transfer_pool_count(total: u64, workers: usize) -> usize {
    if total < 4 * 1024 * 1024 {
        1
    } else if total < 32 * 1024 * 1024 {
        workers.clamp(1, 4)
    } else {
        workers.clamp(1, 16)
    }
}

fn open_exclusive_shared_stage(path: &Path) -> Option<Arc<std::fs::File>> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0x0000_0001)
            .open(path)
            .ok()
            .map(Arc::new)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

fn queued_range_count(total: u64, workers: usize, min_segment: u64) -> usize {
    let workers = workers.clamp(1, 32);
    // Keep request/checkpoint overhead out of small and single-connection transfers.
    if workers == 1 {
        return workers;
    }
    // Cap queued ranges at 8x worker count (max 256) to avoid excessive range
    // requests and edge rate-limiting while keeping tail handoff fast.
    let max_ranges = (workers as u64 * 8).clamp(16, 256);
    (total / min_segment.max(QUEUED_RANGE_BYTES)).clamp(workers as u64, max_ranges) as usize
}

fn suggested_connection_count(total: u64, configured: usize, min_segment: u64) -> usize {
    if total == 0 {
        return 1;
    }
    let by_size = (total / min_segment.max(1)).clamp(1, 32) as usize;
    configured.clamp(1, 32).min(by_size.max(1))
}

fn split_ranges(total: u64, count: usize) -> Vec<ByteRange> {
    if total == 0 {
        return vec![];
    }
    let count = count.max(1).min(total as usize);
    let chunk = total.div_ceil(count as u64);
    let mut ranges = Vec::with_capacity(count);
    let mut start = 0;
    while start < total {
        let end = start.saturating_add(chunk - 1).min(total - 1);
        ranges.push(ByteRange { start, end });
        start = end + 1;
    }
    ranges
}

async fn segment_counters(part_dir: &Path, ranges: &[ByteRange]) -> EngineResult<Segments> {
    let part_dir = part_dir.to_owned();
    let ranges = ranges.to_vec();
    tokio::task::spawn_blocking(move || -> EngineResult<Segments> {
        let shared = match std::fs::read(part_dir.join("transfer.json")) {
            Ok(bytes) => serde_json::from_slice::<PartManifest>(&bytes)
                .map(|manifest| manifest.shared_staging)
                .map_err(|_| {
                    EngineError::Message("Transfer checkpoint is damaged. Restart safely.".into())
                })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        let mut segments = Vec::with_capacity(ranges.len());
        for (index, range) in ranges.iter().enumerate() {
            let path = part_dir.join(format!("{index}.part"));
            let mut downloaded = 0;
            if shared {
                downloaded = part_checkpoint_blocking(&part_dir, index, range.len())?
                    .map_or(0, |saved| saved.bytes);
            } else if let Ok(metadata) = std::fs::metadata(&path) {
                if range.end != u64::MAX && metadata.len() > range.len() {
                    std::fs::remove_file(&path)?;
                } else {
                    downloaded = metadata.len();
                }
            }
            segments.push(SegmentCounter {
                durable: AtomicU64::new(downloaded),
                waiting: AtomicBool::new(true),
                range: *range,
                downloaded: AtomicU64::new(downloaded),
                active: AtomicBool::new(false),
            });
        }
        Ok(Arc::new(segments))
    })
    .await
    .map_err(|error| EngineError::Message(error.to_string()))?
}

async fn unique_destination(directory: &Path, file_name: &str) -> PathBuf {
    let directory = directory.to_owned();
    let file_name = file_name.to_owned();
    let fallback = directory.join(format!("download-{}", Uuid::new_v4()));
    tokio::task::spawn_blocking(move || unique_destination_blocking(&directory, &file_name))
        .await
        .unwrap_or(fallback)
}
fn unique_destination_blocking(directory: &Path, file_name: &str) -> PathBuf {
    let candidate = directory.join(file_name);
    if !candidate.exists() {
        return candidate;
    }

    let path = Path::new(file_name);
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("download");
    let extension = path.extension().and_then(|value| value.to_str());
    for index in 1..10_000 {
        let name = match extension {
            Some(extension) => format!("{stem} ({index}).{extension}"),
            None => format!("{stem} ({index})"),
        };
        let candidate = directory.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    directory.join(format!("{}-{}", stem, Uuid::new_v4()))
}

/// A finished download's staging folder outlives it when another program held
/// the published file open. Its hidden hard link would keep the data alive
/// after the user deletes the file, so the next start removes it. `Completed`
/// is saved only after publication, so nothing in it is needed.
async fn remove_finished_stage(record: &DownloadRecord, part_dir: &Path) {
    let ours = part_dir
        .file_name()
        .is_some_and(|name| *name == *format!(".fetchrail-{}", record.id));
    // Leftovers sit beside a folder that outlived its download; listing the
    // destination for every finished download would slow each start.
    if ours
        && record.status == DownloadStatus::Completed
        && record.torrent.is_none()
        && fs::remove_dir_all(part_dir).await.is_ok()
    {
        crate::staging::remove_leftovers(part_dir).await;
    }
}

/// Names the file a staging file was renamed to for publication, so a resume
/// can put it back if publication did not finish.
const MOVED_STAGE: &str = "moved";

/// On a drive without hard links the finished staging file is renamed into
/// place. If publication did not finish, put it back, so the saved ranges are
/// checked and the download resumes instead of starting over.
async fn restore_moved_stage(part_dir: &Path, id: Uuid) -> std::io::Result<()> {
    let stage = part_dir.join("0.part");
    if fs::try_exists(&stage).await? || fs::try_exists(part_dir.join("publication.json")).await? {
        return Ok(());
    }
    let Ok(moved) = fs::read_to_string(part_dir.join(MOVED_STAGE)).await else {
        return Ok(());
    };
    let moved = PathBuf::from(moved);
    // Only this download's own hidden assembly file beside its staging folder.
    let ours = moved.parent() == part_dir.parent()
        && moved
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with('.') && name.contains(&id.to_string()));
    if ours
        && fs::symlink_metadata(&moved)
            .await
            .is_ok_and(|m| m.is_file())
    {
        crate::platform::publish_noreplace(&moved, &stage)?;
    }
    Ok(())
}

fn hard_link(source: &Path, target: &Path) -> std::io::Result<()> {
    // Tests stand in for a FAT drive, which has no hard links.
    #[cfg(test)]
    if source.with_file_name("no-hard-links").exists() {
        return Err(std::io::ErrorKind::Unsupported.into());
    }
    std::fs::hard_link(source, target)
}

#[cfg(test)]
fn join_parts(
    part_dir: &Path,
    temp_path: &Path,
    ranges: &[ByteRange],
    total: u64,
    merged: &AtomicU64,
    expected_sha256: Option<&str>,
) -> EngineResult<()> {
    join_parts_cancellable(
        part_dir,
        temp_path,
        ranges,
        total,
        merged,
        expected_sha256,
        &CancellationToken::new(),
    )
}

pub(crate) fn diagnostics_join(
    root: &Path,
    output: &Path,
    part_bytes: u64,
    merged: &AtomicU64,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let ranges = (0..8)
        .map(|index| ByteRange {
            start: index * part_bytes,
            end: (index + 1) * part_bytes - 1,
        })
        .collect::<Vec<_>>();
    join_parts_cancellable(root, output, &ranges, part_bytes * 8, merged, None, cancel)
        .map_err(|_| "Copy finalization could not complete.".into())
}

fn join_parts_cancellable(
    part_dir: &Path,
    temp_path: &Path,
    ranges: &[ByteRange],
    total: u64,
    merged: &AtomicU64,
    expected_sha256: Option<&str>,
    cancel: &CancellationToken,
) -> EngineResult<()> {
    if cancel.is_cancelled() {
        return Err(EngineError::Cancelled);
    }
    if ranges.len() == 1 {
        let source = part_dir.join("0.part");
        let metadata = std::fs::symlink_metadata(&source)?;
        let expected = if ranges[0].end == u64::MAX {
            total
        } else {
            ranges[0].len()
        };
        if !metadata.is_file() || metadata.len() != expected || expected != total {
            return Err(EngineError::Message(
                "Part 0 has an unexpected size. Retry the download.".into(),
            ));
        }
        // Keep the original resume file until publication. On the same filesystem
        // a hard link avoids reading and writing the entire payload a second time.
        // A file system without hard links (FAT, exFAT) renames it instead, after
        // noting where it went so a resume can put it back. Other cases copy below.
        let linked = hard_link(&source, temp_path);
        let moved = match &linked {
            // Never replace a file already at the assembly name.
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                let mut note = std::fs::File::create(part_dir.join(MOVED_STAGE))?;
                note.write_all(temp_path.to_string_lossy().as_bytes())?;
                note.sync_all()?;
                crate::platform::publish_noreplace(&source, temp_path).is_ok()
            }
            _ => false,
        };
        let linked = linked.is_ok();
        if linked || moved {
            let checked = (|| -> EngineResult<()> {
                let output = if moved {
                    std::fs::OpenOptions::new().write(true).open(temp_path)?
                } else {
                    std::fs::OpenOptions::new().read(true).open(temp_path)?
                };
                if let Some(expected) = expected_sha256 {
                    verify_file_hash(temp_path, expected, cancel)?;
                }
                if output.metadata()?.len() != total {
                    return Err(EngineError::Message(
                        "Part size changed while joining.".into(),
                    ));
                }
                merged.store(total, Ordering::Relaxed);
                // Hard-linked single staging file was already synced before publication.
                if moved {
                    output.sync_all()?;
                }
                Ok(())
            })();
            if checked.is_err() && moved {
                // Put the only copy back where a resume looks for it.
                let _ = crate::platform::publish_noreplace(temp_path, &source);
            }
            return checked;
        }
    }
    let parent = temp_path
        .parent()
        .ok_or_else(|| EngineError::Message("Invalid destination path.".into()))?;
    let available = crate::platform::available_space(parent)?;
    if available < total {
        return Err(EngineError::Message(format!("The destination has {available} bytes available but finalization needs {total}. Free space and resume this download.")));
    }
    let mut output_options = std::fs::OpenOptions::new();
    output_options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        output_options
            .custom_flags(windows::Win32::Storage::FileSystem::FILE_FLAG_SEQUENTIAL_SCAN.0);
    }
    let mut output = output_options.open(temp_path)?;
    let contiguous = {
        let mut offset = 0u64;
        ranges.iter().all(|range| {
            let ok = range.end != u64::MAX && range.start == offset;
            if ok {
                offset = range.end.saturating_add(1);
            }
            ok
        }) && offset == total
    };
    if ranges.len() >= 2 && total >= 32 * 1024 * 1024 && expected_sha256.is_none() && contiguous {
        for (index, range) in ranges.iter().enumerate() {
            let meta = std::fs::metadata(part_dir.join(format!("{index}.part")))?;
            if meta.len() != range.len() {
                return Err(EngineError::Message(format!(
                    "Part {index} has an unexpected size. Retry the download."
                )));
            }
        }
        output.set_len(total)?;
        let next = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let error_slot: std::sync::Mutex<Option<EngineError>> = std::sync::Mutex::new(None);
        let workers = ranges.len().min(4);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let next = &next;
                let failed = &failed;
                let error_slot = &error_slot;
                scope.spawn(move || {
                    const PARALLEL_COPY_BUFFER: usize = 4 * 1024 * 1024;
                    let mut buffer = vec![0u8; PARALLEL_COPY_BUFFER];
                    while !failed.load(Ordering::Acquire) {
                        if cancel.is_cancelled() {
                            failed.store(true, Ordering::Release);
                            let mut slot = error_slot.lock().unwrap_or_else(|e| e.into_inner());
                            if slot.is_none() {
                                *slot = Some(EngineError::Cancelled);
                            }
                            break;
                        }
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(range) = ranges.get(index) else {
                            break;
                        };
                        let expected = range.len();
                        let res = (|| -> EngineResult<()> {
                            let mut in_opts = std::fs::OpenOptions::new();
                            in_opts.read(true);
                            #[cfg(windows)]
                            {
                                use std::os::windows::fs::OpenOptionsExt;
                                in_opts.custom_flags(
                                    windows::Win32::Storage::FileSystem::FILE_FLAG_SEQUENTIAL_SCAN
                                        .0,
                                );
                            }
                            let mut input = in_opts.open(part_dir.join(format!("{index}.part")))?;
                            if input.metadata()?.len() != expected {
                                return Err(EngineError::Message(format!(
                                    "Part {index} has an unexpected size. Retry the download."
                                )));
                            }
                            let mut writer =
                                std::fs::OpenOptions::new().write(true).open(temp_path)?;
                            writer.seek(std::io::SeekFrom::Start(range.start))?;
                            let mut copied = 0u64;
                            loop {
                                if cancel.is_cancelled() {
                                    return Err(EngineError::Cancelled);
                                }
                                if failed.load(Ordering::Acquire) {
                                    return Ok(());
                                }
                                let read = match input.read(&mut buffer) {
                                    Err(error)
                                        if error.kind() == std::io::ErrorKind::Interrupted =>
                                    {
                                        continue
                                    }
                                    result => result?,
                                };
                                if read == 0 {
                                    break;
                                }
                                copied += read as u64;
                                if copied > expected {
                                    return Err(EngineError::Message(
                                        "Part size changed while joining.".into(),
                                    ));
                                }
                                writer.write_all(&buffer[..read])?;
                                merged.fetch_add(read as u64, Ordering::Relaxed);
                            }
                            if copied != expected {
                                return Err(EngineError::Message(
                                    "Part size changed while joining.".into(),
                                ));
                            }
                            Ok(())
                        })();
                        if let Err(err) = res {
                            failed.store(true, Ordering::Release);
                            let mut slot = error_slot.lock().unwrap_or_else(|e| e.into_inner());
                            if slot.is_none() {
                                *slot = Some(err);
                            }
                            break;
                        }
                    }
                });
            }
        });
        if let Some(error) = error_slot.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(error);
        }
        if merged.load(Ordering::Relaxed) != total {
            return Err(EngineError::Message(
                "Joined file has an unexpected size.".into(),
            ));
        }
        output.sync_all()?;
        return Ok(());
    }
    if total > 0 {
        output.set_len(total)?;
    }
    let mut hash = expected_sha256.map(|_| Sha256::new());
    let mut buffer = vec![0; MERGE_BUFFER_SIZE];
    let mut joined = 0;
    for (index, range) in ranges.iter().enumerate() {
        let mut in_opts = std::fs::OpenOptions::new();
        in_opts.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            in_opts.custom_flags(windows::Win32::Storage::FileSystem::FILE_FLAG_SEQUENTIAL_SCAN.0);
        }
        let mut input = in_opts.open(part_dir.join(format!("{index}.part")))?;
        let expected = if range.end == u64::MAX {
            total
        } else {
            range.len()
        };
        if input.metadata()?.len() != expected {
            return Err(EngineError::Message(format!(
                "Part {index} has an unexpected size. Retry the download."
            )));
        }
        let mut copied = 0;
        loop {
            if cancel.is_cancelled() {
                return Err(EngineError::Cancelled);
            }
            let read = match input.read(&mut buffer) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if read == 0 {
                break;
            }
            copied += read as u64;
            if copied > expected || joined + read as u64 > total {
                return Err(EngineError::Message(
                    "Part size changed while joining.".into(),
                ));
            }
            output.write_all(&buffer[..read])?;
            if let Some(hash) = &mut hash {
                hash.update(&buffer[..read]);
            }
            joined += read as u64;
            merged.store(joined, Ordering::Relaxed);
        }
        if copied != expected {
            return Err(EngineError::Message(
                "Part size changed while joining.".into(),
            ));
        }
    }
    if joined != total {
        return Err(EngineError::Message(
            "Joined file has an unexpected size.".into(),
        ));
    }
    if let (Some(hash), Some(expected)) = (hash, expected_sha256) {
        if format!("{:x}", hash.finalize()) != expected {
            return Err(EngineError::Observed(crate::health::Cause::Integrity, "SHA-256 verification failed. The file was not published; check the source and expected checksum."));
        }
    }
    output.sync_all()?;
    Ok(())
}

fn verify_file_hash(path: &Path, expected: &str, cancel: &CancellationToken) -> EngineResult<()> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows::Win32::Storage::FileSystem::FILE_FLAG_SEQUENTIAL_SCAN.0);
    }
    let actual = crate::integrity::sha256_reader(options.open(path)?, cancel).map_err(|error| {
        if cancel.is_cancelled() {
            EngineError::Cancelled
        } else {
            EngineError::Io(error)
        }
    })?;
    if actual != expected {
        return Err(EngineError::Observed(
            crate::health::Cause::Integrity,
            "Output failed SHA-256 verification. The file was not published.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod audit_tests;
#[cfg(test)]
mod cleanup_tests;
#[cfg(test)]
mod source_progress_tests;
#[cfg(test)]
mod transfer_tests;

#[cfg(test)]
mod tests {
    use super::{
        context_headers, default_settings, private_assembly_suffix, reject_html_page,
        unique_destination_blocking, StoredDownload,
    };
    use crate::model::{BrowserRequestContext, DownloadSettings};
    use chrono::{DateTime, Duration as ChronoDuration, Utc};
    use reqwest::header::{
        HeaderMap, HeaderValue, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE,
    };
    use serde_json::json;
    use std::path::Path;
    use uuid::Uuid;

    use super::{
        content_length_from_headers, file_name_from_headers, parse_content_range,
        record_is_dispatch_ready, safe_file_name, split_ranges, suggested_connection_count,
    };
    use crate::model::{DownloadRecord, DownloadStatus};

    #[tokio::test]
    async fn explicit_proxy_routes_http_requests_without_resolving_target_locally() {
        use crate::model::{NetworkProxy, NetworkProxyMode};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let proxy_server = tokio::spawn(async move {
            let (mut socket, _) =
                tokio::time::timeout(std::time::Duration::from_secs(4), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
            let mut request = vec![0u8; 2048];
            let received = socket.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..received]);
            assert!(
                request.starts_with("GET http://not-a-real-host.invalid/file HTTP/1.1"),
                "explicit proxy must receive absolute target URL"
            );
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
                )
                .await
                .unwrap();
        });
        let config = NetworkProxy {
            mode: NetworkProxyMode::Http,
            host: "127.0.0.1".into(),
            port,
        };
        let selected = super::validated_http_proxy(&config).unwrap().unwrap();
        let client = super::download_client_builder()
            .no_proxy()
            .proxy(selected)
            .build()
            .unwrap();
        let body = tokio::time::timeout(
            std::time::Duration::from_secs(4),
            client.get("http://not-a-real-host.invalid/file").send(),
        )
        .await
        .unwrap()
        .unwrap()
        .bytes()
        .await
        .unwrap();
        assert_eq!(body, b"hello"[..]);
        proxy_server.await.unwrap();
    }

    #[tokio::test]
    async fn failed_explicit_proxy_does_not_fall_back_to_a_direct_origin() {
        use crate::model::{NetworkProxy, NetworkProxyMode};
        use tokio::net::TcpListener;

        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_port = origin.local_addr().unwrap().port();
        let proxy_socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let unused_port = proxy_socket.local_addr().unwrap().port();
        drop(proxy_socket);
        let config = NetworkProxy {
            mode: NetworkProxyMode::Http,
            host: "127.0.0.1".into(),
            port: unused_port,
        };
        let selected = super::validated_http_proxy(&config).unwrap().unwrap();
        let client = super::download_client_builder()
            .no_proxy()
            .proxy(selected)
            .connect_timeout(std::time::Duration::from_secs(1))
            .build()
            .unwrap();
        let target = format!("http://127.0.0.1:{origin_port}/must-stay-unreached");
        assert!(
            client.get(&target).send().await.is_err(),
            "an unavailable selected proxy must fail closed"
        );
        assert!(tokio::time::timeout(std::time::Duration::from_millis(150), origin.accept()).await.is_err(),
            "NO_PROXY or system settings must not bypass the explicit proxy to a direct destination");
    }

    #[tokio::test]
    async fn socks5_proxy_resolves_the_target_hostname_remotely() {
        use crate::model::{NetworkProxy, NetworkProxyMode};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) =
                tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
            let mut greeting = [0; 3];
            stream.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            stream.write_all(&[5, 0]).await.unwrap();
            let mut request = [0; 4];
            stream.read_exact(&mut request).await.unwrap();
            assert_eq!(
                request,
                [5, 1, 0, 3],
                "SOCKS5 remote DNS must send a domain rather than a local IP address"
            );
            let mut length = [0; 1];
            stream.read_exact(&mut length).await.unwrap();
            let mut domain = vec![0; length[0] as usize];
            stream.read_exact(&mut domain).await.unwrap();
            assert_eq!(domain, b"unresolvable-proxy-test.invalid");
            let mut target_port = [0; 2];
            stream.read_exact(&mut target_port).await.unwrap();
            assert_eq!(u16::from_be_bytes(target_port), 80);
            stream
                .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 80])
                .await
                .unwrap();
            let mut http = [0; 1024];
            let received = stream.read(&mut http).await.unwrap();
            assert!(String::from_utf8_lossy(&http[..received]).starts_with("GET /segment HTTP/1.1"));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nSOCK")
                .await
                .unwrap();
        });
        let config = NetworkProxy {
            mode: NetworkProxyMode::Socks5,
            host: "127.0.0.1".into(),
            port,
        };
        let proxy = super::validated_http_proxy(&config).unwrap().unwrap();
        let client = super::download_client_builder()
            .no_proxy()
            .proxy(proxy)
            .build()
            .unwrap();
        let body = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client
                .get("http://unresolvable-proxy-test.invalid/segment")
                .send(),
        )
        .await
        .unwrap()
        .unwrap()
        .bytes()
        .await
        .unwrap();
        assert_eq!(body, b"SOCK"[..]);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn settings_and_consent_migrate_both_generations_with_the_secret_policy() {
        let root = std::env::temp_dir().join(format!("fetchrail-settings-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let path = root.join("settings.json");
        let mut legacy = default_settings(Path::new("Downloads"));
        legacy.torrent.proxy_password = "synthetic-proxy-secret".into();
        tokio::fs::write(&path, serde_json::to_vec(&legacy).unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            path.with_extension("json.backup"),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .await
        .unwrap();
        super::write_settings_atomic(&path, &legacy).await.unwrap();
        for file in [&path, &path.with_extension("json.backup")] {
            let stored: DownloadSettings = crate::state_store::read(file).unwrap();
            let raw = tokio::fs::read_to_string(file).await.unwrap();
            assert!(raw.contains("fetchrail_state"));
            assert!(!raw.contains("synthetic-proxy-secret"));
            if cfg!(windows) {
                assert_eq!(stored.torrent.proxy_password, "synthetic-proxy-secret");
            } else {
                assert!(stored.torrent.proxy_password.is_empty());
            }
        }
        let settings = tokio::sync::RwLock::new(legacy);
        let collector = crate::analytics::Analytics::new(&crate::analytics::Consent::default());
        super::persist_analytics_choice(&settings, &collector, &path, true)
            .await
            .unwrap();
        super::persist_analytics_choice(&settings, &collector, &path, false)
            .await
            .unwrap();
        let saved: DownloadSettings = crate::state_store::read(&path).unwrap();
        assert!(!saved.analytics_consent.active());
        let quality = crate::quality::Quality::default();
        for enabled in [true, false] {
            super::persist_quality_choice(&settings, &quality, &path, enabled)
                .await
                .unwrap();
            for file in [&path, &path.with_extension("json.backup")] {
                let stored: DownloadSettings = crate::state_store::read(file).unwrap();
                let raw = tokio::fs::read_to_string(file).await.unwrap();
                assert!(raw.contains("fetchrail_state"));
                assert!(!raw.contains("synthetic-proxy-secret"));
                if cfg!(windows) {
                    assert_eq!(stored.torrent.proxy_password, "synthetic-proxy-secret");
                } else {
                    assert!(stored.torrent.proxy_password.is_empty());
                }
                assert!(!stored.analytics_consent.active());
            }
        }
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn reliability_receipts_preserve_independent_choices_and_refuse_stale_restores() {
        let root =
            std::env::temp_dir().join(format!("fetchrail-quality-consent-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let path = root.join("settings.json");
        let mut initial = default_settings(Path::new("Downloads"));
        initial.analytics_consent = crate::analytics::Consent::choice(true);
        let settings = tokio::sync::RwLock::new(initial);
        let quality = crate::quality::Quality::default();
        super::persist_quality_choice(&settings, &quality, &path, true)
            .await
            .unwrap();
        let saved: DownloadSettings = crate::state_store::read(&path).unwrap();
        assert!(saved.analytics_consent.active() && saved.quality_consent.active());
        let mut restored = saved.clone();
        super::apply_privacy_receipts(&mut restored, &root);
        assert!(restored.quality_consent.active());
        let mut stale_draft = saved.clone();
        super::persist_quality_choice(&settings, &quality, &path, false)
            .await
            .unwrap();
        stale_draft.preserve_analytics_consent(&*settings.read().await);
        assert!(!stale_draft.quality_consent.active());
        let mut restored = saved.clone();
        super::apply_privacy_receipts(&mut restored, &root);
        assert!(
            !restored.quality_consent.active(),
            "Restoring an old settings backup does not undo withdrawal"
        );
        assert!(
            restored.analytics_consent.active(),
            "v2 withdrawal does not revoke v1"
        );
        tokio::fs::write(root.join("quality-consent.json"), b"corrupt")
            .await
            .unwrap();
        let mut restored = saved.clone();
        super::apply_privacy_receipts(&mut restored, &root);
        assert!(!restored.quality_consent.active());
        let blocked = root.join("blocked");
        tokio::fs::write(&blocked, b"file").await.unwrap();
        assert!(super::persist_quality_choice(
            &settings,
            &quality,
            &blocked.join("settings.json"),
            true
        )
        .await
        .is_err());
        assert!(!settings.read().await.quality_consent.active());
        assert!(
            quality.prepare().is_none(),
            "Failed storage cannot enable collection"
        );
        let failed_grant_path = root.join("main-settings-is-directory");
        tokio::fs::create_dir_all(&failed_grant_path).await.unwrap();
        let v1 = crate::analytics::Analytics::new(&crate::analytics::Consent::choice(false));
        let off = tokio::sync::RwLock::new(default_settings(Path::new("Downloads")));
        assert!(
            super::persist_analytics_choice(&off, &v1, &failed_grant_path, true)
                .await
                .is_err()
        );
        let mut restarted = default_settings(Path::new("Downloads"));
        super::apply_privacy_receipts(&mut restarted, &root);
        assert!(
            !restarted.analytics_consent.active(),
            "A partial grant receipt never enables declined main settings"
        );
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn analytics_choice_persists_and_failure_does_not_enable_or_hide_an_undecided_choice() {
        use crate::analytics::{Analytics, Consent};
        use tokio::sync::RwLock;
        let root = std::env::temp_dir().join(format!("fetchrail-consent-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let settings = RwLock::new(default_settings(Path::new("Downloads")));
        let collector = Analytics::new(&Consent::default());
        let path = root.join("settings.json");
        super::persist_analytics_choice(&settings, &collector, &path, true)
            .await
            .unwrap();
        let saved: DownloadSettings = super::read_saved_json(&path).await.unwrap().unwrap();
        assert!(saved.analytics_consent.active());
        let stale = saved.clone();
        super::persist_analytics_choice(&settings, &collector, &path, false)
            .await
            .unwrap();
        let saved: DownloadSettings = super::read_saved_json(&path).await.unwrap().unwrap();
        assert!(saved.analytics_consent.decided && !saved.analytics_consent.active());
        let mut stale_draft = stale;
        stale_draft.preserve_analytics_consent(&*settings.read().await);
        assert!(
            !stale_draft.analytics_consent.active(),
            "Stale full-settings draft cannot restore a grant"
        );
        // A file used as the parent directory guarantees saving fails on every platform.
        let blocked = root.join("not-a-directory");
        tokio::fs::write(&blocked, b"blocked").await.unwrap();
        *settings.write().await = default_settings(Path::new("Downloads"));
        let result = super::persist_analytics_choice(
            &settings,
            &collector,
            &blocked.join("settings.json"),
            true,
        )
        .await;
        assert!(result.is_err());
        assert!(
            !settings.read().await.analytics_consent.decided,
            "Failure keeps an initial choice undecided so its error remains visible"
        );
        assert!(collector.prepare().is_none());
        super::persist_analytics_choice(&settings, &collector, &path, true)
            .await
            .unwrap();
        assert!(collector.prepare().is_some());
        assert!(super::persist_analytics_choice(
            &settings,
            &collector,
            &blocked.join("settings.json"),
            false
        )
        .await
        .is_err());
        assert!(!settings.read().await.analytics_consent.active());
        assert!(
            collector.prepare().is_none(),
            "Failed withdrawal still stops collection in this run"
        );
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[test]
    fn mixed_engine_budgets_reclaim_capacity_without_exceeding_the_cap() {
        for limit in [2, 3, 10, 1024, 1048576] {
            let mut allocation = super::download_budgets(limit, true, true);
            for _ in 0..20 {
                allocation = super::rebalance_download_budgets(limit, allocation, (limit, 0));
                assert_eq!(allocation.0 + allocation.1, limit);
                assert!(allocation.0 > 0 && allocation.1 > 0);
            }
            assert!(allocation.0 >= limit / 2);
            for _ in 0..20 {
                allocation = super::rebalance_download_budgets(limit, allocation, (0, limit));
                assert_eq!(allocation.0 + allocation.1, limit);
                assert!(allocation.0 > 0 && allocation.1 > 0);
            }
            assert!(allocation.1 >= limit / 2);
        }
        assert_eq!(super::download_budgets(0, true, true), (0, 0));
        assert_eq!(super::download_budgets(1024, false, true), (1, 1024));
    }

    #[test]
    fn retry_after_and_origin_budgets_keep_server_cooldowns() {
        let now = DateTime::parse_from_rfc3339("2026-10-09T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut headers = HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, HeaderValue::from_static("2"));
        assert_eq!(
            super::retry_after(&headers, now),
            Some(std::time::Duration::from_secs(2))
        );
        headers.insert(
            reqwest::header::RETRY_AFTER,
            HeaderValue::from_static("Fri, 09 Oct 2026 12:00:03 GMT"),
        );
        assert_eq!(
            super::retry_after(&headers, now),
            Some(std::time::Duration::from_secs(3))
        );
        headers.insert(
            reqwest::header::RETRY_AFTER,
            HeaderValue::from_static("invalid"),
        );
        assert_eq!(super::retry_after(&headers, now), None);
        headers.insert(
            reqwest::header::RETRY_AFTER,
            HeaderValue::from_static("Fri, 09 Oct 2026 12:00:03 GMT"),
        );
        assert_eq!(
            super::retry_after(&headers, now + ChronoDuration::milliseconds(500)),
            Some(std::time::Duration::from_millis(2500))
        );
        let first = super::origin_budget(&url::Url::parse("https://example.com/a").unwrap());
        let second = super::origin_budget(&url::Url::parse("https://example.com/b").unwrap());
        let third = super::origin_budget(&url::Url::parse("https://example.com:8443/a").unwrap());
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        assert!(!std::sync::Arc::ptr_eq(&first, &third));
    }

    #[tokio::test]
    async fn origin_cooldown_survives_the_last_request() {
        use tokio_util::sync::CancellationToken;
        let url = url::Url::parse(&format!("http://{}.test/file", uuid::Uuid::new_v4())).unwrap();
        let gate = super::origin_budget(&url);
        gate.cool_down(std::time::Duration::from_millis(100)).await;
        let weak = std::sync::Arc::downgrade(&gate);
        drop(gate);
        let shared = super::origin_budget(&url);
        assert!(std::sync::Arc::ptr_eq(&shared, &weak.upgrade().unwrap()));
        let cancel = CancellationToken::new();
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(30),
            shared.acquire(32, &cancel)
        )
        .await
        .is_err());
        assert!(shared.acquire(32, &cancel).await.is_some());
    }

    #[test]
    fn expected_hashes_are_validated_and_mismatches_reject_final_output() {
        use sha2::{Digest, Sha256};
        assert!(super::normalize_sha256(Some("invalid")).is_err());
        assert_eq!(
            super::normalize_sha256(Some(&"A".repeat(64)))
                .unwrap()
                .unwrap(),
            "a".repeat(64)
        );
        let root = std::env::temp_dir().join(format!("fetchrail-hash-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("0.part"), b"bytes").unwrap();
        let merged = std::sync::atomic::AtomicU64::new(0);
        let hash = format!("{:x}", Sha256::digest(b"bytes"));
        let output = root.join("complete.tmp");
        super::join_parts(
            &root,
            &output,
            &super::split_ranges(5, 1),
            5,
            &merged,
            Some(&hash),
        )
        .unwrap();
        super::verify_file_hash(&output, &hash, &tokio_util::sync::CancellationToken::new())
            .unwrap();
        std::fs::remove_file(&output).unwrap();
        let error = super::join_parts(
            &root,
            &output,
            &super::split_ranges(5, 1),
            5,
            &merged,
            Some(&"0".repeat(64)),
        )
        .unwrap_err();
        assert!(error.to_string().contains("SHA-256"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn html_landing_pages_are_rejected_but_html_attachments_are_downloadable() {
        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        assert!(reject_html_page(&headers).is_err());
        headers.insert(
            reqwest::header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=report.html"),
        );
        assert!(reject_html_page(&headers).is_ok());
    }

    #[test]
    fn browser_headers_are_validated_and_kept_out_of_public_records() {
        let context = BrowserRequestContext {
            origin: None,
            cookie: Some("session=secret".into()),
            ..Default::default()
        };
        let headers = context_headers(Some(&context)).unwrap();
        assert!(headers[reqwest::header::COOKIE].is_sensitive());
        let record = queued_record(DownloadStatus::Scheduled, "Default", None);
        let stored = StoredDownload {
            torrent_priorities: None,
            record,
            request_context: Some(context),
            browser_verification: None,
            mirror_urls: vec!["https://mirror.example.com/file?token=private-source-secret".into()],
            staging_dir: Some("D:/Downloads/.fetchrail-staged".into()),
        };
        let disk = serde_json::to_string(&stored).unwrap();
        assert!(disk.contains("session=secret"));
        assert!(
            disk.contains("private-source-secret"),
            "alternative mirrors belong to the private state only"
        );
        let loaded: StoredDownload = serde_json::from_str(&disk).unwrap();
        assert!(!serde_json::to_string(&loaded.record)
            .unwrap()
            .contains("secret"));
        assert_eq!(
            loaded.request_context.unwrap().cookie.as_deref(),
            Some("session=secret")
        );
        // A restart must find parts staged next to the destination.
        assert_eq!(
            loaded.staging_dir.as_deref(),
            Some(Path::new("D:/Downloads/.fetchrail-staged"))
        );
        assert!(context_headers(Some(&BrowserRequestContext {
            origin: None,
            referer: Some("bad\r\nheader".into()),
            ..Default::default()
        }))
        .is_err());
    }

    #[test]
    fn queued_ranges_preserve_small_transfers_limits_and_geometry() {
        let gib = 1024u64.pow(3);
        for (total, workers, minimum, expected, pools) in [
            (32 * 1024 * 1024, 4, 4 * 1024 * 1024, 4, 4),
            (2 * gib, 16, 4 * 1024 * 1024, 32, 16),
            (8 * gib - 1, 32, 0, 127, 16),
            (8 * gib, 2, 0, 16, 2),
            (8 * gib, 3, 0, 24, 3),
            (8 * gib, 16, 0, 128, 16),
            (21_618_816_672, 16, 0, 128, 16),
            (21_618_816_672, 1, 0, 1, 1),
            (21_618_816_672, 16, 512 * 1024 * 1024, 40, 16),
            (1024 * gib, 32, 0, 256, 16),
        ] {
            let count = super::queued_range_count(total, workers, minimum);
            assert_eq!(count, expected);
            assert_eq!(super::transfer_pool_count(total, workers), pools);
            assert!(pools <= workers && pools <= 16);
            let ranges = split_ranges(total, count);
            assert_eq!(ranges.iter().map(|range| range.len()).sum::<u64>(), total);
            assert!(ranges
                .windows(2)
                .all(|pair| pair[0].end + 1 == pair[1].start));
        }
    }

    #[test]
    fn ranges_cover_file_without_overlap() {
        let ranges = split_ranges(10_000_003, 8);
        assert_eq!(ranges.first().unwrap().start, 0);
        assert_eq!(ranges.last().unwrap().end, 10_000_002);
        for window in ranges.windows(2) {
            assert_eq!(window[0].end + 1, window[1].start);
        }
        assert_eq!(
            ranges.iter().map(|range| range.len()).sum::<u64>(),
            10_000_003
        );
    }

    #[test]
    fn connection_count_respects_minimum_segment_size() {
        assert_eq!(
            suggested_connection_count(3 * 1024 * 1024, 8, 4 * 1024 * 1024),
            1
        );
        assert_eq!(
            suggested_connection_count(40 * 1024 * 1024, 8, 4 * 1024 * 1024),
            8
        );
    }

    #[test]
    fn unsafe_file_names_are_sanitized() {
        assert_eq!(safe_file_name("  report?.zip  "), "report.zip");
        assert_eq!(safe_file_name("..."), "download");
    }

    #[test]
    fn long_file_names_leave_room_for_assembly_and_duplicate_names() {
        let dir = std::env::temp_dir().join(format!("fetchrail-long-name-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let long_extension = format!("report.{}", "x".repeat(200));
        for raw in [
            format!("{}.pdf", "é".repeat(150)),
            "a".repeat(300),
            long_extension,
        ] {
            let name = safe_file_name(&raw);
            assert!(name.len() <= 140, "{} bytes", name.len());
            // The hidden assembly file, named as merge_parts names it.
            let assembly = format!(
                ".{}.{}.{}{}",
                safe_file_name(&name),
                Uuid::new_v4(),
                Uuid::new_v4(),
                private_assembly_suffix(&name)
            );
            std::fs::write(dir.join(&assembly), b"x").unwrap();
            std::fs::write(dir.join(&name), b"x").unwrap();
            std::fs::write(unique_destination_blocking(&dir, &name), b"x").unwrap();
        }
        assert!(safe_file_name(&format!("{}.pdf", "é".repeat(150))).ends_with("é.pdf"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn server_file_names_support_encoded_names_and_quoted_parameters() {
        let mut headers = HeaderMap::new();
        for (value, expected) in [
            ("attachment; filename=\"Palworld-SteamRIP.com.rar\"", Some("Palworld-SteamRIP.com.rar")),
            ("attachment; filename=\"fallback.rar\"; filename*=UTF-8'en'Palworld-SteamRIP.com.rar", Some("Palworld-SteamRIP.com.rar")),
            ("attachment; FILENAME* = UTF-8''caf%C3%A9%20archive.rar; filename=fallback.rar", Some("café archive.rar")),
            ("attachment; filename=\"report; final.zip\"", Some("report; final.zip")),
            ("attachment; filename*=UTF-8''%FF; filename=fallback.rar", Some("fallback.rar")),
            ("attachment; filename=\"\"", None),
        ] {
            headers.insert(CONTENT_DISPOSITION, HeaderValue::from_str(value).unwrap());
            assert_eq!(file_name_from_headers(&headers).as_deref(), expected, "{value}");
        }
    }

    #[test]
    fn head_content_length_comes_from_header() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("33554432"));
        assert_eq!(content_length_from_headers(&headers), Some(33_554_432));
    }

    #[test]
    fn content_range_is_parsed_strictly() {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_RANGE,
            HeaderValue::from_static("bytes 100-199/1000"),
        );
        assert_eq!(parse_content_range(&headers), Some((100, 199, Some(1000))));

        headers.insert(
            CONTENT_RANGE,
            HeaderValue::from_static("bytes 200-100/1000"),
        );
        assert_eq!(parse_content_range(&headers), None);
        headers.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 0-1000/1000"));
        assert_eq!(parse_content_range(&headers), None);
    }

    fn queued_record(
        status: DownloadStatus,
        queue: &str,
        scheduled_for: Option<chrono::DateTime<Utc>>,
    ) -> DownloadRecord {
        DownloadRecord {
            extra: Default::default(),
            torrent: None,
            expected_sha256: None,
            id: Uuid::new_v4(),
            url: "https://example.com/file.bin".into(),
            file_name: "file.bin".into(),
            destination: "C:\\Downloads\\file.bin".into(),
            status,
            total_bytes: None,
            downloaded_bytes: 0,
            merged_bytes: 0,
            speed_bps: 0,
            eta_seconds: None,
            connections: 8,
            requested_connections: Some(8),
            connections_manual: true,
            error: None,
            created_at: Utc::now(),
            finished_at: None,
            queue: queue.into(),
            scheduled_for,
            segments: Vec::new(),
            name_locked: false,
            speed_limit_bps: 0,
            resume_supported: None,
            completion_options: Default::default(),
            progress_requested: false,
        }
    }

    #[test]
    fn local_history_preserves_checksums_and_private_context_stays_private() {
        let record = queued_record(DownloadStatus::Completed, "Default", None);
        let mut value = serde_json::to_value(record).unwrap();
        value["sha256"] = json!("a".repeat(64));
        value["handoffCommitted"] = json!(true);
        value["requestContext"] = json!({"cookie":"private-session"});
        let stored: StoredDownload = serde_json::from_value(value).unwrap();
        let public = serde_json::to_value(&stored.record).unwrap();
        assert_eq!(public["sha256"], "a".repeat(64));
        assert_eq!(public["handoffCommitted"], true);
        assert!(public.get("requestContext").is_none());
        assert_eq!(
            stored.request_context.as_ref().unwrap().cookie.as_deref(),
            Some("private-session")
        );
        let roundtrip = serde_json::to_value(stored).unwrap();
        assert_eq!(roundtrip["requestContext"]["cookie"], "private-session");
        let mut settings = serde_json::to_value(default_settings(Path::new("Downloads"))).unwrap();
        settings["bandwidthLimitKbps"] = json!(64);
        settings["maxRequestsPerOrigin"] = json!(16);
        let settings: DownloadSettings = serde_json::from_value(settings).unwrap();
        let mut settings = settings.normalized();
        let restored = serde_json::to_value(&settings).unwrap();
        assert_eq!(restored["speedLimitBps"], 65536);
        assert_eq!(restored["maxRequestsPerOrigin"], 16);
        settings.speed_limit_bps = 0;
        assert_eq!(settings.normalized().speed_limit_bps, 0);
    }

    #[test]
    fn scheduler_waits_for_future_time_and_paused_queue() {
        let now = Utc::now();
        let future = queued_record(
            DownloadStatus::Scheduled,
            "Default",
            Some(now + ChronoDuration::minutes(10)),
        );
        assert!(!record_is_dispatch_ready(&future, &[], now));

        let overdue = queued_record(
            DownloadStatus::Scheduled,
            "Night",
            Some(now - ChronoDuration::minutes(1)),
        );
        assert!(!record_is_dispatch_ready(
            &overdue,
            &["Night".to_string()],
            now
        ));
        assert!(record_is_dispatch_ready(&overdue, &[], now));
    }

    #[test]
    fn scheduler_only_dispatches_queue_states() {
        let now = Utc::now();
        let paused = queued_record(DownloadStatus::Paused, "Default", None);
        let queued = queued_record(DownloadStatus::Queued, "Default", None);
        assert!(!record_is_dispatch_ready(&paused, &[], now));
        assert!(record_is_dispatch_ready(&queued, &[], now));
    }

    #[test]
    fn download_priority_ages_fairly_and_defaults_to_normal() {
        let now = Utc::now();
        let mut low = queued_record(DownloadStatus::Queued, "Default", None);
        let mut urgent = low.clone();
        urgent.created_at = now - ChronoDuration::minutes(5);
        urgent.extra.insert("queuePriority".into(), json!(4));
        low.extra.insert("queuePriority".into(), json!(0));
        low.created_at = now - ChronoDuration::hours(5);
        assert_eq!(super::queue_priority_score(&low, now), 4);
        assert_eq!(super::queue_priority_score(&urgent, now), 4);
        assert!(
            low.created_at < urgent.created_at,
            "older low-priority task wins after aging"
        );
        let normal = queued_record(DownloadStatus::Queued, "Default", None);
        assert_eq!(super::queue_priority_score(&normal, now), 2);
        low.created_at = now + ChronoDuration::minutes(5);
        assert_eq!(
            super::queue_priority_score(&low, now),
            0,
            "future timestamps cannot gain aging"
        );
        low.extra.insert("queuePriority".into(), json!(1000));
        assert_eq!(
            super::queue_priority_score(&low, now),
            4,
            "corrupt priorities are bounded"
        );
    }

    #[test]
    fn provisional_browser_records_never_dispatch_even_with_runnable_status() {
        let now = Utc::now();
        for status in [DownloadStatus::Queued, DownloadStatus::Scheduled] {
            let mut record = queued_record(status, "Default", None);
            record.extra.insert("handoffId".into(), json!("opaque:0"));
            record.extra.insert("handoffCommitted".into(), json!(false));
            assert!(super::require_committed_handoff(&record).is_err());
            assert!(!record_is_dispatch_ready(&record, &[], now));
            record.extra.insert("handoffCommitted".into(), json!(true));
            assert!(super::require_committed_handoff(&record).is_ok());
            assert!(record_is_dispatch_ready(&record, &[], now));
        }
    }

    #[tokio::test]
    async fn connections_report_saved_bytes_per_part() {
        let dir = std::env::temp_dir().join(format!("fetchrail-segments-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("0.part"), [0u8; 30])
            .await
            .unwrap();
        tokio::fs::write(dir.join("1.part"), [0u8; 51])
            .await
            .unwrap();
        let counters = super::segment_counters(&dir, &split_ranges(100, 2))
            .await
            .unwrap();
        let parts = super::segment_progress(&counters, &[7.9]);
        assert_eq!(
            parts.iter().map(|part| part.start).collect::<Vec<_>>(),
            [0, 50]
        );
        assert_eq!(parts[0].length, Some(50));
        assert_eq!((parts[0].downloaded_bytes, parts[0].speed_bps), (30, 7));
        assert_eq!(
            parts[1].downloaded_bytes, 0,
            "an oversized part restarts from zero"
        );
        assert!(!dir.join("1.part").exists());

        let unknown = [super::ByteRange {
            start: 0,
            end: u64::MAX,
        }];
        let counters = super::segment_counters(&dir, &unknown).await.unwrap();
        assert_eq!(super::segment_progress(&counters, &[])[0].length, None);
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn joining_preserves_order_and_counts_bytes_across_buffers() {
        let dir = std::env::temp_dir().join(format!("fetchrail-join-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let total = (super::MERGE_BUFFER_SIZE * 3 + 123) as u64;
        let ranges = split_ranges(total, 2);
        for (index, range) in ranges.iter().enumerate() {
            tokio::fs::write(
                dir.join(format!("{index}.part")),
                vec![index as u8 + 1; range.len() as usize],
            )
            .await
            .unwrap();
        }
        let output = dir.join("joined");
        let merged = std::sync::atomic::AtomicU64::new(0);
        super::join_parts(&dir, &output, &ranges, total, &merged, None).unwrap();
        let bytes = tokio::fs::read(&output).await.unwrap();
        assert_eq!(bytes.len() as u64, total);
        assert!(bytes[..ranges[0].len() as usize]
            .iter()
            .all(|byte| *byte == 1));
        assert!(bytes[ranges[0].len() as usize..]
            .iter()
            .all(|byte| *byte == 2));
        assert_eq!(merged.load(std::sync::atomic::Ordering::Relaxed), total);
        assert!(
            dir.join("0.part").exists(),
            "Keep parts until the final rename succeeds"
        );
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn joining_handles_unknown_lengths_empty_files_and_rejects_bad_parts() {
        let dir = std::env::temp_dir().join(format!("fetchrail-join-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let output = dir.join("joined");
        let merged = std::sync::atomic::AtomicU64::new(0);
        let unknown = [super::ByteRange {
            start: 0,
            end: u64::MAX,
        }];
        tokio::fs::write(dir.join("0.part"), b"single stream")
            .await
            .unwrap();
        super::join_parts(&dir, &output, &unknown, 13, &merged, None).unwrap();
        assert_eq!(tokio::fs::read(&output).await.unwrap(), b"single stream");
        assert_eq!(merged.load(std::sync::atomic::Ordering::Relaxed), 13);
        assert!(super::join_parts(&dir, &output, &[], 0, &merged, None).is_err());
        assert_eq!(
            tokio::fs::read(&output).await.unwrap(),
            b"single stream",
            "Existing output must not be truncated"
        );
        tokio::fs::remove_file(&output).await.unwrap();

        merged.store(0, std::sync::atomic::Ordering::Relaxed);
        super::join_parts(&dir, &output, &[], 0, &merged, None).unwrap();
        assert_eq!(tokio::fs::metadata(&output).await.unwrap().len(), 0);
        tokio::fs::remove_file(&output).await.unwrap();
        for invalid_size in [12, 14] {
            assert!(
                super::join_parts(&dir, &output, &unknown, invalid_size, &merged, None).is_err()
            );
            assert_eq!(merged.load(std::sync::atomic::Ordering::Relaxed), 0);
            assert!(
                !output.exists(),
                "Invalid single parts must not create output"
            );
        }
        assert!(super::join_parts(&dir, &output, &split_ranges(26, 2), 26, &merged, None).is_err());
        tokio::fs::remove_file(&output).await.unwrap();
        assert!(super::join_parts(&dir, &output, &[], 1, &merged, None).is_err());
        let mut old_record =
            serde_json::to_value(queued_record(DownloadStatus::Paused, "Default", None)).unwrap();
        old_record.as_object_mut().unwrap().remove("mergedBytes");
        assert_eq!(
            serde_json::from_value::<DownloadRecord>(old_record)
                .unwrap()
                .merged_bytes,
            0
        );
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[test]
    fn single_part_finalization_preserves_resume_bytes_and_rejects_hashes_and_collisions() {
        use sha2::{Digest, Sha256};
        let dir = std::env::temp_dir().join(format!("fetchrail-link-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let payload = b"committed resume bytes";
        let part = dir.join("0.part");
        let output = dir.join("joined");
        std::fs::write(&part, payload).unwrap();
        let total = payload.len() as u64;
        let ranges = split_ranges(total, 1);
        let merged = std::sync::atomic::AtomicU64::new(0);
        let expected = format!("{:x}", Sha256::digest(payload));
        super::join_parts(&dir, &output, &ranges, total, &merged, Some(&expected)).unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), payload);
        assert_eq!(std::fs::read(&part).unwrap(), payload);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                std::fs::metadata(&part).unwrap().ino(),
                std::fs::metadata(&output).unwrap().ino()
            );
        }
        std::fs::remove_file(&output).unwrap();
        assert!(super::join_parts(
            &dir,
            &output,
            &ranges,
            total,
            &merged,
            Some(&"0".repeat(64))
        )
        .is_err());
        std::fs::remove_file(&output).unwrap();
        assert_eq!(
            std::fs::read(&part).unwrap(),
            payload,
            "Hash rejection keeps resume data"
        );
        std::fs::write(&output, b"existing destination").unwrap();
        assert!(super::join_parts(&dir, &output, &ranges, total, &merged, None).is_err());
        assert_eq!(std::fs::read(&output).unwrap(), b"existing destination");
        assert_eq!(std::fs::read(&part).unwrap(), payload);
        std::fs::remove_dir_all(dir).unwrap();
    }

    // A drive without hard links (FAT, exFAT) renames the finished staging file
    // into place instead of copying it, so it needs no room for a second copy.
    // A failed check puts it back, and a resume undoes an unfinished publication.
    #[tokio::test]
    async fn without_hard_links_the_stage_is_moved_and_put_back_for_a_resume() {
        let root = std::env::temp_dir().join(format!("fetchrail-no-links-{}", Uuid::new_v4()));
        let id = Uuid::new_v4();
        let dir = root.join(format!(".fetchrail-{id}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("no-hard-links"), b"").unwrap();
        let payload = b"finished bytes".to_vec();
        let total = payload.len() as u64;
        std::fs::write(dir.join("0.part"), &payload).unwrap();
        let ranges = split_ranges(total, 1);
        let merged = std::sync::atomic::AtomicU64::new(0);

        let rejected = root.join(format!(".file.{id}.rejected.fetchrail-part"));
        let wrong = "0".repeat(64);
        assert!(super::join_parts(&dir, &rejected, &ranges, total, &merged, Some(&wrong)).is_err());
        assert!(!rejected.exists());
        assert_eq!(std::fs::read(dir.join("0.part")).unwrap(), payload);

        let output = root.join(format!(".file.{id}.moved.fetchrail-part"));
        super::join_parts(&dir, &output, &ranges, total, &merged, None).unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), payload);
        assert!(!dir.join("0.part").exists(), "moved, not copied");

        super::restore_moved_stage(&dir, id).await.unwrap();
        assert_eq!(std::fs::read(dir.join("0.part")).unwrap(), payload);
        assert!(!output.exists());

        // Only this download's own assembly file comes back.
        std::fs::remove_file(dir.join("0.part")).unwrap();
        let foreign = root.join("someone-else.bin");
        std::fs::write(&foreign, b"x").unwrap();
        std::fs::write(
            dir.join(super::MOVED_STAGE),
            foreign.to_string_lossy().as_bytes(),
        )
        .unwrap();
        super::restore_moved_stage(&dir, id).await.unwrap();
        assert!(foreign.exists() && !dir.join("0.part").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    // A finished download's staging folder left behind is removed on the next
    // start, with its leftovers; an unfinished download's is kept, and so is a
    // folder not named for the download.
    #[tokio::test]
    async fn a_finished_downloads_leftover_stage_is_removed_on_start() {
        let root = std::env::temp_dir().join(format!("fetchrail-finished-{}", Uuid::new_v4()));
        let record = |id: Uuid, status: &str| -> DownloadRecord {
            serde_json::from_value(json!({
                "id": id, "url": "http://127.0.0.1/file.bin", "fileName": "file.bin",
                "destination": root.join("file.bin"), "status": status, "totalBytes": 1,
                "downloadedBytes": 1, "speedBps": 0, "etaSeconds": null,
                "connections": 1, "error": null, "createdAt": Utc::now(), "finishedAt": null,
            }))
            .unwrap()
        };
        for (status, kept) in [
            ("completed", false),
            ("paused", true),
            ("downloading", true),
        ] {
            let id = Uuid::new_v4();
            let stage = root.join(format!(".fetchrail-{id}"));
            let moving = root.join(format!(".fetchrail-{id}.moving"));
            for folder in [&stage, &moving] {
                std::fs::create_dir_all(folder).unwrap();
                std::fs::write(folder.join("0.part"), b"x").unwrap();
            }
            super::remove_finished_stage(&record(id, status), &stage).await;
            assert_eq!(stage.exists(), kept, "{status}");
            assert_eq!(moving.exists(), kept, "{status}");
        }
        let id = Uuid::new_v4();
        let foreign = root.join("Downloads");
        std::fs::create_dir_all(&foreign).unwrap();
        super::remove_finished_stage(&record(id, "completed"), &foreign).await;
        assert!(foreign.exists(), "not named for this download");
        // Every finished download runs this at start: without its staging
        // folder the user's folder is not listed, so its leftovers stay.
        let id = Uuid::new_v4();
        let moving = root.join(format!(".fetchrail-{id}.moving"));
        std::fs::create_dir_all(&moving).unwrap();
        let stage = root.join(format!(".fetchrail-{id}"));
        super::remove_finished_stage(&record(id, "completed"), &stage).await;
        assert!(
            moving.exists(),
            "listed although its staging folder was gone"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    // Without hard links the prepared output is the only copy of the staged
    // bytes. Retiring it, as a change of folder or name does, puts it back.
    #[cfg(windows)]
    #[tokio::test]
    async fn retiring_a_moved_stage_keeps_the_only_copy() {
        use super::{open_publication_file, MergeCheckpoint};
        use sha2::{Digest, Sha256};
        let root = std::env::temp_dir().join(format!("fetchrail-retire-moved-{}", Uuid::new_v4()));
        let id = Uuid::new_v4();
        let dir = root.join(format!(".fetchrail-{id}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("no-hard-links"), b"").unwrap();
        let payload = b"finished bytes".to_vec();
        let total = payload.len() as u64;
        std::fs::write(dir.join("0.part"), &payload).unwrap();
        let manifest = b"{}".to_vec();
        std::fs::write(dir.join("transfer.json"), &manifest).unwrap();
        let output = root.join(format!(
            ".file.bin.{id}.{}{}",
            Uuid::new_v4(),
            private_assembly_suffix("file.bin")
        ));
        let merged = std::sync::atomic::AtomicU64::new(0);
        super::join_parts(&dir, &output, &split_ranges(total, 1), total, &merged, None).unwrap();
        assert!(!dir.join("0.part").exists(), "moved, not copied");
        std::fs::write(
            dir.join("merge.json"),
            serde_json::to_vec(&MergeCheckpoint {
                file_name: output.file_name().unwrap().to_str().unwrap().into(),
                total,
                fingerprint: format!("{:x}", Sha256::digest(&manifest)),
                expected_sha256: None,
                identity: Some(open_publication_file(&output).unwrap().0),
            })
            .unwrap(),
        )
        .unwrap();
        let record: DownloadRecord = serde_json::from_value(json!({
            "id": id, "url": "http://127.0.0.1/file.bin", "fileName": "file.bin",
            "destination": root.join("file.bin"), "status": "failed", "totalBytes": total,
            "downloadedBytes": total, "speedBps": 0, "etaSeconds": null,
            "connections": 1, "error": null, "createdAt": Utc::now(), "finishedAt": null,
        }))
        .unwrap();

        super::cleanup_prepared_output(dir.clone(), record)
            .await
            .unwrap();
        assert_eq!(std::fs::read(dir.join("0.part")).unwrap(), payload);
        assert!(!output.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn single_part_finalization_copies_across_filesystems() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("fetchrail-cross-device-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let Some(shared) = std::fs::metadata("/dev/shm").ok() else {
            std::fs::remove_dir_all(dir).unwrap();
            return;
        };
        if shared.dev() == std::fs::metadata(&dir).unwrap().dev() {
            std::fs::remove_dir_all(dir).unwrap();
            return;
        }
        let output = std::path::Path::new("/dev/shm")
            .join(format!("fetchrail-cross-device-{}", Uuid::new_v4()));
        std::fs::write(dir.join("0.part"), b"cross-device bytes").unwrap();
        super::join_parts(
            &dir,
            &output,
            &split_ranges(18, 1),
            18,
            &std::sync::atomic::AtomicU64::new(0),
            None,
        )
        .unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), b"cross-device bytes");
        assert_eq!(
            std::fs::read(dir.join("0.part")).unwrap(),
            b"cross-device bytes"
        );
        std::fs::remove_file(output).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn insufficient_part_space_preserves_validated_resume_bytes() {
        let dir = std::env::temp_dir().join(format!("fetchrail-space-test-{}", Uuid::new_v4()));
        let total = u64::MAX - 1;
        let probe = super::ProbeResult {
            total_bytes: Some(total),
            accepts_ranges: true,
            suggested_file_name: None,
            validator: Some("\"v1\"".into()),
            final_url: None,
        };
        let ranges = split_ranges(total, 1);
        let error = super::prepare_parts(&dir, &probe, &ranges)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("remaining parts need"));
        tokio::fs::write(dir.join("0.part"), b"partial")
            .await
            .unwrap();
        let error = super::prepare_parts(&dir, &probe, &ranges)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("remaining parts need"));
        assert_eq!(
            tokio::fs::read(dir.join("0.part")).await.unwrap(),
            b"partial"
        );
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn saved_parts_only_resume_for_the_same_representation_and_layout() {
        let dir = std::env::temp_dir().join(format!("fetchrail-parts-test-{}", Uuid::new_v4()));
        let probe = super::ProbeResult {
            total_bytes: Some(100),
            accepts_ranges: true,
            suggested_file_name: None,
            validator: Some("\"v1\"".into()),
            final_url: None,
        };
        let ranges = split_ranges(100, 2);
        super::prepare_parts(&dir, &probe, &ranges).await.unwrap();
        tokio::fs::write(dir.join("0.part"), b"partial")
            .await
            .unwrap();
        super::prepare_parts(&dir, &probe, &ranges).await.unwrap();
        assert_eq!(
            tokio::fs::read(dir.join("0.part")).await.unwrap(),
            b"partial"
        );
        let changed = super::ProbeResult {
            validator: Some("\"v2\"".into()),
            ..probe.clone()
        };
        super::prepare_parts(&dir, &changed, &ranges).await.unwrap();
        assert!(!dir.join("0.part").exists());
        tokio::fs::write(dir.join("0.part"), b"partial")
            .await
            .unwrap();
        super::prepare_parts(&dir, &changed, &split_ranges(100, 1))
            .await
            .unwrap();
        assert!(!dir.join("0.part").exists());
        tokio::fs::write(dir.join("0.part"), b"partial")
            .await
            .unwrap();
        let unverified = super::ProbeResult {
            validator: None,
            ..changed
        };
        super::prepare_parts(&dir, &unverified, &split_ranges(100, 1))
            .await
            .unwrap();
        assert!(!dir.join("0.part").exists());
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }
}
