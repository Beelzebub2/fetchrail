use super::*;
use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    thread,
};

// Use the same HTTP stack as the real-app fixtures, with persistent connections
// for complete responses and an intentional early close for the dropped body.
const HTTP_FIXTURE: &str = r#"
import { createServer } from 'node:http';
const total = Number(process.argv[1]), mode = process.argv[2], base = mode.replace(/^lastmod-/, '').replace(/-ignore$/, '');
const body = Buffer.alloc(mode === 'uneven-rates' ? 64 * 1024 : 16 * 1024, mode === 'corrupt' ? 0x4b : 0x5a);
let failed = false, active = 0, peak = 0, firstRangeRequests = 0, redirects = 0, routeRefreshed = false, flaky = 0;
let refusedPeer = false, recoveredPrimary = false;
const served = [];
const handler = (request, response) => {
  if (request.url === '/stats') { response.end(JSON.stringify({peak, served, redirects})); return; }
  if (mode === 'redirect-anonymous' && request.url !== '/destination') {
    redirects++; response.writeHead(302, {Location: '/destination'}).end(); return;
  }
  if (mode === 'redirect-expired') {
    if (request.url !== '/destination') {
      routeRefreshed = true; redirects++; response.writeHead(302, {Location: '/destination'}).end(); return;
    }
    if (!routeRefreshed) { response.writeHead(403).end(); return; }
    if (request.headers['if-range'] !== '"fixture"') { response.writeHead(400).end(); return; }
  }
  if (mode.startsWith('probe-') && request.method === 'HEAD') {
    const headers = {'Content-Type': 'application/octet-stream', 'Content-Length': total};
    if (mode !== 'probe-head-changed') headers['Accept-Ranges'] = 'bytes';
    if (!mode.startsWith('probe-get-validator')) headers.ETag = '"fixture"';
    if (mode === 'probe-get-validator-head-name') headers['Content-Disposition'] = 'attachment; filename="head.bin"';
    if (mode === 'probe-head-changed') {
      headers['Content-Length'] = total + 1024;
      headers['Content-Disposition'] = 'attachment; filename="old.bin"';
      headers.ETag = '"old"';
    }
    response.writeHead(200, headers).end(); return;
  }
  if (mode === 'probe-slow-get' && !request.delayed) { request.delayed = true; setTimeout(() => handler(request, response), 1500); return; }
  if (mode === 'redirect-secret' && request.url !== '/destination') {
    response.writeHead(302, {Location: `http://127.0.0.1:${target.address().port}/destination`}).end(); return;
  }
  if (mode === 'redirect-loop') { response.writeHead(302, {Location: request.url}).end(); return; }
  if (mode === 'no-content' && request.method === 'GET') { response.writeHead(204).end(); return; }
  if (mode === 'redirect-secret' && ['cookie', 'authorization', 'origin', 'referer'].some(name => request.headers[name])) {
    response.writeHead(400).end(); return;
  }
  if (mode === 'forbid-unranged-if-range' && request.headers['if-range'] && !request.headers.range) { response.writeHead(400).end(); return; }
  const range = /^bytes=(\d+)-(\d*)$/.exec(request.headers.range ?? '');
  if (mode === 'bounded-only' && range && !range[2]) { response.writeHead(400).end(); return; }
  if (mode === 'handoff-range-denied' && range) { response.writeHead(403).end(); return; }
  if (mode === 'handoff-range-slow' && range) { setTimeout(() => { if (!response.destroyed) response.writeHead(403).end(); }, 3500); return; }
  if (mode === 'handoff-range-throttled' && range) { response.writeHead(429, {'Retry-After': '60'}).end(); return; }
  let start = range ? Number(range[1]) : 0;
  let end = range?.[2] ? Number(range[2]) : total - 1;
  if (mode === 'handoff-drop-after-refusal' && range && !recoveredPrimary) {
    if (start >= total / 4) {
      refusedPeer = true;
      response.writeHead(403).end();
      return;
    }
    recoveredPrimary = true;
  }
  console.log(JSON.stringify([start, end]));
  const visit = {start, end, at: performance.now(), url: request.url}; served.push(visit);
  // The second quarter keeps failing (flaky: six times; dead: always) while the rest is healthy.
  if ((mode === 'dead-range' || (mode.startsWith('flaky-range') && flaky < 6)) && start >= total/4 && start < total/2) {
    flaky++;
    setTimeout(() => { if (!response.destroyed) response.writeHead(503, {'Retry-After': '0', 'Content-Length': 0}).end(); }, 100);
    return;
  }
  const renewal = mode.startsWith('renewal-');
  const rangeAttempt = renewal && end === total/4-1 ? ++firstRangeRequests : 0;
  active++; peak = Math.max(peak, active);
  let ended = false;
  const done = () => { if (!ended) { ended = true; active--; visit.done = performance.now(); } };
  response.once('finish', done); response.once('close', done);
  const fail = start === 0 && !failed;
  if (start === 0) failed = true;
  if (mode === 'retry' && fail) {
    setTimeout(() => {
      if (!response.destroyed) response.writeHead(503, {'Content-Length': 0}).end();
    }, 40);
    return;
  }
  if ((mode === 'mirror-tail-fallback' && end < total/4-1)
      || (mode === 'mirror-tail-unavailable' && start > 0 && start < total/4)) {
    response.writeHead(503, {'Content-Length': 0, 'Retry-After': '0'}).end(); return;
  }
  if (mode === 'mirror-tail-forbidden' && end < total/4-1) {
    response.writeHead(403, {'Content-Length': 0}).end(); return;
  }
  const ignoredRange = mode === 'ignore' || mode === 'drop-ignore' || (mode === 'mirror-tail-ignore' && end < total/4-1);
  if (ignoredRange) { start = 0; end = total - 1; }
  const partial = range && !ignoredRange;
  const headers = {'Content-Type': 'application/octet-stream'};
  if (partial) headers['Content-Range'] = `bytes ${start + Number(mode === 'invalid')}-${end}/${total}`;
  if (mode === 'mirror-tail-invalid' && end < total/4-1) headers['Content-Range'] = `bytes ${start+1}-${end}/${total}`;
  if (!['unknown', 'short', 'overlong'].includes(mode)) headers['Content-Length'] = end - start + 1;
  const dropPrimary = mode === 'handoff-drop-after-refusal' && !range;
  if ((base === 'drop' && fail) || dropPrimary) headers.Connection = 'close';
  if (mode === 'compressed') headers['Content-Encoding'] = 'gzip';
  else headers.ETag = mode === 'changed' ? '\"v2\"' : ['trickle', 'validated-slow'].includes(mode) || mode.startsWith('mirror-tail') ? '\"v1\"' : '\"fixture\"';
  if (mode === 'mirror-tail-changed' && end < total/4-1) headers.ETag = '"changed-after-parent"';
  if (mode === 'handoff-range-changed' && range) headers.ETag = '"changed"';
  if (mode === 'handoff-no-validator') delete headers.ETag;
  if (mode === 'handoff-no-ranges') headers['Accept-Ranges'] = 'none';
  if (mode.startsWith('lastmod')) {
    // kernel.org's shape: known length, an old Last-Modified, no ETag and no Content-Disposition.
    delete headers.ETag;
    headers['Last-Modified'] = mode === 'lastmod-changed' && start > 0 ? 'Tue, 02 Jan 2024 00:00:00 GMT' : 'Mon, 01 Jan 2024 00:00:00 GMT';
    // Fail loudly if a date-based If-Range is ever sent.
    if (request.headers['if-range']) { response.writeHead(412).end(); return; }
  }
  response.writeHead(partial ? 206 : 200, headers);
  response.flushHeaders();
  if (mode === 'weak' && fail) { response.write(body.subarray(0, 1024)); return; }
  const count = (['drop', 'short'].includes(base) && fail) || dropPrimary ? 123456 : end - start + 1;
  let remaining = count;
  let paused = false;
  const began = performance.now();
  const pacedRate = mode === 'slow-group' ? (start < total * 3 / 8 && start % (total / 8) === 0 ? 128 * 1024 : 512 * 1024)
    : renewal ? (rangeAttempt === 1 ? 64*1024 : rangeAttempt === 2 ? (['renewal-steady', 'renewal-final-slow'].includes(mode) ? 64*1024 : 512*1024) : mode === 'renewal-final-slow' && rangeAttempt === 3 ? 64*1024 : 2*1024*1024)
    // Elapsed-time budgets catch up after coarse Windows timers. A fixed 2 ms
    // delay per block can keep healthy peers occupied until ordinary recovery.
    : mode.startsWith('mirror-tail') ? 8*1024*1024
    : mode === 'flaky-range-slow' ? 128*1024
    : ['queued-skew', 'queued-gated'].includes(mode) && start === 0 ? 2e6 : 0;
  function pump() {
    if (mode === 'host-pause' && !paused && remaining < count - 1024 * 1024) { paused = true; setTimeout(pump, 12000); return; }
    while (!response.destroyed && remaining > 0) {
      // Assert queue order without depending on disk/CPU timing under parallel CI load.
      if (mode === 'queued-gated' && start === 0 && remaining <= body.length && !served.some(visit => visit.start >= total / 2) && performance.now()-began < 20000) { setTimeout(pump, 5); return; }
      const trickling = ((mode === 'trickle' || mode.startsWith('mirror-tail')) && fail && remaining < count - 1024 * 1024)
        || (mode === 'renewal-regresses' && rangeAttempt === 2);
      const effectiveRate = mode === 'renewal-final-slow' && rangeAttempt === 3 && performance.now()-began >= 25000 ? 2*1024*1024 : pacedRate;
      const budget = effectiveRate ? Math.max(0, body.length + Math.floor((performance.now()-began)/1000*effectiveRate) - (count-remaining)) : body.length;
      if (!budget) { setTimeout(pump, Math.max(1,(count-remaining)/effectiveRate*1000-(performance.now()-began))); return; }
      const size = Math.min(remaining, budget, trickling ? 64 : mode === 'uneven-rates' && start > 0 ? 16 * 1024 : body.length);
      const blocked = !response.write(body.subarray(0, size));
      remaining -= size;
      if (remaining === 0) {
        // A chunked body can run past the Content-Range it announced.
        if (mode === 'overlong') response.write(body.subarray(0, 1024));
        // Give clients time to consume the final prefix before HTTP closes the
        // truncated response; an immediate Windows reset can discard that packet.
        if (dropPrimary) {
          const disconnect = () => {
            if (response.destroyed) return;
            if (refusedPeer) setTimeout(() => response.end(), 100);
            else setTimeout(disconnect, 10);
          };
          disconnect();
        }
        else if (base === 'drop' && fail) setTimeout(() => response.end(), 100);
        else response.end();
        return;
      }
      const delay = mode === 'uneven-rates' ? (start === 0 ? 0 : 20) : trickling ? 50 : ['validated-slow', 'weak', 'host-pause'].includes(mode) ? 10 : ['slow', 'retry', 'drop', 'trickle'].includes(base) ? 2 : 0;
      const next = () => delay ? setTimeout(pump, delay) : pump();
      if (blocked) { response.once('drain', next); return; }
      if (delay) { setTimeout(pump, delay); return; }
    }
  }
  if (mode === 'uneven-rates' && start === 0) setTimeout(pump, 1000);
  else pump();
};
const server = createServer(handler), target = createServer(handler);
const start = () => server.listen(0, '127.0.0.1', () => console.log(JSON.stringify({port: server.address().port})));
if (mode === 'redirect-secret') target.listen(0, '127.0.0.1', start); else start();
"#;

struct TestServer {
    url: Url,
    requests: Arc<Mutex<Vec<(u64, u64)>>>,
    process: Child,
    worker: Option<thread::JoinHandle<()>>,
}

impl TestServer {
    fn new(total: u64, mode: &'static str) -> Self {
        let http2 = mode.starts_with("h2-");
        let mut command = Command::new("node");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut process = command
            .args([
                "--input-type=module",
                "--eval",
                if http2 {
                    include_str!("fixtures/http2-reset.mjs")
                } else {
                    HTTP_FIXTURE
                },
                &total.to_string(),
                mode,
            ])
            .env(
                "FETCHRAIL_H2_FIXTURE_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/src/engine/fixtures"),
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("Native HTTP fixtures require the project's Node.js runtime");
        let mut output = BufReader::new(process.stdout.take().unwrap());
        let mut ready = String::new();
        output.read_line(&mut ready).unwrap();
        let ready: serde_json::Value = serde_json::from_str(&ready).unwrap();
        let port = ready["port"].as_u64().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let worker = thread::spawn({
            let requests = requests.clone();
            move || {
                for line in output.lines().map_while(Result::ok) {
                    let range: (u64, u64) = serde_json::from_str(&line).unwrap();
                    requests.lock().unwrap().push(range);
                }
            }
        });
        Self {
            url: Url::parse(&format!(
                "{}://127.0.0.1:{port}/file.bin",
                if http2 { "https" } else { "http" }
            ))
            .unwrap(),
            requests,
            process,
            worker: Some(worker),
        }
    }
}

#[tokio::test]
async fn checkpoint_sync_overlaps_receiving_and_cancel_drains_before_resume() {
    let total = 32 * 1024 * 1024;
    let server = TestServer::new(total, "validated-slow");
    let (dir, _, mut probe) = parts(total, 4).await;
    probe.validator = Some("\"v1\"".into());
    let ranges = split_ranges(total, 4);
    prepare_parts(&dir, &probe, &ranges).await.unwrap();
    let segments = segment_counters(&dir, &ranges).await.unwrap();
    let cancel = CancellationToken::new();
    let client = download_client_builder().no_proxy().build().unwrap();
    let mut download_task = task();
    Arc::get_mut(&mut download_task)
        .unwrap()
        .checkpoint_test_delay = Duration::from_millis(600);
    let limiter = RateLimiter::new(0);
    let (result, _) = tokio::join!(
        DownloadManager::download_ranges(
            &client,
            &limiter,
            &download_task,
            &cancel,
            &server.url,
            &dir,
            &segments,
            &probe
        ),
        async {
            tokio::time::timeout(Duration::from_secs(8), async {
                while !download_task
                    .health
                    .snapshot(false)
                    .stages
                    .iter()
                    .any(|s| s.phase == crate::health::Phase::Sync && s.active > 0)
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("A deliberately delayed checkpoint must start");
            let before: u64 = segments
                .iter()
                .map(|s| s.downloaded.load(Ordering::Relaxed))
                .sum();
            tokio::time::sleep(Duration::from_millis(150)).await;
            let after: u64 = segments
                .iter()
                .map(|s| s.downloaded.load(Ordering::Relaxed))
                .sum();
            assert!(
                after > before,
                "Receiving must continue while earlier prefix sync is pending"
            );
            cancel.cancel();
        }
    );
    assert!(matches!(result, Err(EngineError::Cancelled)));
    assert!(
        download_task
            .health
            .snapshot(false)
            .stages
            .iter()
            .all(|s| s.active == 0),
        "Cancellation joins every checkpoint before returning"
    );
    for (index, segment) in segments.iter().enumerate() {
        let saved = part_checkpoint(&dir, index, segment.range.len())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.bytes, segment.downloaded.load(Ordering::Relaxed));
        assert_eq!(saved.bytes, segment.durable.load(Ordering::Relaxed));
    }
    Arc::get_mut(&mut download_task)
        .unwrap()
        .checkpoint_test_delay = Duration::ZERO;
    let resumed = segment_counters(&dir, &ranges).await.unwrap();
    DownloadManager::download_ranges(
        &client,
        &limiter,
        &download_task,
        &CancellationToken::new(),
        &server.url,
        &dir,
        &resumed,
        &probe,
    )
    .await
    .unwrap();
    let bytes = fs::read(dir.join("0.part")).await.unwrap();
    assert_eq!(bytes.len() as u64, total);
    assert!(bytes.iter().all(|b| *b == 0x5a));
    for (index, range) in ranges.iter().enumerate() {
        let saved = part_checkpoint(&dir, index, range.len())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.bytes, range.len());
        assert_eq!(
            saved.sha256,
            format!(
                "{:x}",
                Sha256::digest(&bytes[range.start as usize..=range.end as usize])
            )
        );
    }
    fs::remove_dir_all(dir).await.unwrap();
}

impl Drop for TestServer {
    fn drop(&mut self) {
        // Only this fixture's child is terminated; wait and join release every pipe.
        let _ = self.process.kill();
        let _ = self.process.wait();
        self.worker.take().unwrap().join().unwrap();
    }
}

fn task() -> Arc<DownloadTask> {
    let record = serde_json::from_value(serde_json::json!({
        "id": Uuid::new_v4(), "url": "http://127.0.0.1/file.bin",
        "fileName": "file.bin", "destination": "file.bin", "status": "downloading",
        "totalBytes": null, "downloadedBytes": 0, "speedBps": 0,
        "etaSeconds": null, "connections": 4, "error": null,
        "createdAt": Utc::now(), "finishedAt": null
    }))
    .unwrap();
    Arc::new(DownloadTask::new(record, None, None, None))
}

#[tokio::test]
async fn remote_analytics_excludes_unsupported_transports_but_keeps_local_health() {
    for (url, torrent, supported) in [
        (
            "http://telemetry-sentinel.invalid/private?token=source-sentinel",
            false,
            true,
        ),
        (
            "https://telemetry-sentinel.invalid/private?token=source-sentinel",
            false,
            true,
        ),
        ("magnet:?xt=urn:btih:source-sentinel", true, true),
        (
            "ftp://telemetry-sentinel.invalid/private?token=source-sentinel",
            false,
            false,
        ),
        (
            "ftps://telemetry-sentinel.invalid/private?token=source-sentinel",
            false,
            false,
        ),
        (
            "sftp://telemetry-sentinel.invalid/private?token=source-sentinel",
            false,
            false,
        ),
        ("not-a-valid-url-source-sentinel", false, false),
    ] {
        let analytics = crate::analytics::Analytics::new(&crate::analytics::Consent::choice(true));
        analytics
            .quality
            .configure(&crate::quality::Consent::choice(true));
        let mut record = task().record.read().await.clone();
        record.url = url.into();
        record.torrent = torrent.then(Default::default);
        let task = DownloadTask::new(
            record,
            None,
            analytics.prepare(),
            analytics.quality.prepare(),
        );
        assert_eq!(task.analytics_sample.lock().unwrap().is_some(), supported);
        assert_eq!(task.quality_sample.lock().unwrap().is_some(), supported);

        task.health.accepted();
        task.health.completed(1024);
        assert!(
            task.health.snapshot(torrent).durable_completed_ms.is_some(),
            "Transport eligibility must not remove local completion evidence"
        );
        if let Some(sample) = task.quality_sample.lock().unwrap().as_mut() {
            analytics.quality.added(sample, torrent);
            analytics.quality.outcome(
                sample,
                torrent,
                if torrent {
                    crate::quality::Outcome::TorrentSelectedReady
                } else {
                    crate::quality::Outcome::HttpDurable
                },
                Some(1024),
                &task.health.snapshot(torrent),
            );
        }
        let report = serde_json::to_value(analytics.quality.preview().unwrap()).unwrap();
        if supported {
            assert_eq!(
                report["counters"][if torrent {
                    "torrent_accepted"
                } else {
                    "http_accepted"
                }],
                1
            );
            assert_eq!(
                report["counters"][if torrent {
                    "torrent_selected_ready"
                } else {
                    "http_verified_durable"
                }],
                1
            );
        } else {
            assert!(report["counters"].as_object().unwrap().is_empty());
            assert!(report["histograms"].as_object().unwrap().is_empty());
        }
        let serialized = report.to_string();
        assert!(!serialized.contains("source-sentinel"));
        assert!(!serialized.contains("telemetry-sentinel.invalid"));
    }
}

#[tokio::test]
async fn safe_transport_faults_observe_boundaries_without_inventing_dns_or_tls_causes() {
    use crate::health::{Cause, Confidence, Health, Phase};
    struct FailedDns;
    impl reqwest::dns::Resolve for FailedDns {
        fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
            Box::pin(async { Err(std::io::Error::from(std::io::ErrorKind::NotFound).into()) })
        }
    }
    fn check(health: &Health, error: EngineError, cause: Cause, phase: Phase) {
        assert_eq!(health.failed_phase(), Some(phase));
        assert_eq!(
            error.health_cause(health.failed_phase()),
            cause,
            "{error:?}"
        );
        health.cause(error.health_cause(health.failed_phase()));
        let report = health.snapshot(false);
        assert!(report
            .causes
            .iter()
            .any(|&(actual, n)| actual == cause && n == 1));
        assert!(matches!(report.diagnosis.confidence, Confidence::Observed));
        assert!(report.durable_completed_ms.is_none());
        assert!(!serde_json::to_string(&report).unwrap().contains("secret"));
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let refused = format!("http://{}/secret", listener.local_addr().unwrap());
    drop(listener);
    let client = download_client_builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let health = Health::default();
    let result = send_admitted(
        &client,
        client.get(refused),
        &CancellationToken::new(),
        Some(&health),
        #[cfg(feature = "test-tools")]
        None,
    )
    .await;
    check(
        &health,
        result.err().unwrap(),
        Cause::DnsOrConnect,
        Phase::Headers,
    );

    let client = download_client_builder()
        .no_proxy()
        .dns_resolver(Arc::new(FailedDns))
        .build()
        .unwrap();
    let health = Health::default();
    let result = send_admitted(
        &client,
        client.get("http://secret.invalid/"),
        &CancellationToken::new(),
        Some(&health),
        #[cfg(feature = "test-tools")]
        None,
    )
    .await;
    check(
        &health,
        result.err().unwrap(),
        Cause::DnsOrConnect,
        Phase::Headers,
    );

    let tls = TestServer::new(1024, "h2-reset-always");
    let health = Health::default();
    let client = download_client_builder().no_proxy().build().unwrap();
    let result = send_admitted(
        &client,
        client.head(tls.url.clone()),
        &CancellationToken::new(),
        Some(&health),
        #[cfg(feature = "test-tools")]
        None,
    )
    .await;
    check(
        &health,
        result.err().unwrap(),
        Cause::DnsOrConnect,
        Phase::Headers,
    );

    let body = TestServer::new(1024 * 1024, "weak");
    let client = download_client_builder()
        .no_proxy()
        // Header scheduling can exceed 100 ms under parallel load; the body never finishes.
        .read_timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let health = Health::default();
    let (response, _origin, _global) = send_admitted(
        &client,
        client.get(body.url.clone()),
        &CancellationToken::new(),
        Some(&health),
        #[cfg(feature = "test-tools")]
        None,
    )
    .await
    .unwrap();
    let result = {
        let span = health.guard(Phase::Body);
        let result = response.bytes().await.map_err(EngineError::from);
        span.observe(&result);
        result
    };
    check(&health, result.unwrap_err(), Cause::Timeout, Phase::Body);
    let body = TestServer::new(1024 * 1024, "weak");
    let task = task();
    let (dir, segments, probe) = parts(1024 * 1024, 1).await;
    DownloadManager::download_ranges(
        &client,
        &RateLimiter::new(0),
        &task,
        &CancellationToken::new(),
        &body.url,
        &dir,
        &segments,
        &probe,
    )
    .await
    .unwrap();
    let report = task.health.snapshot(false);
    assert!(
        report
            .events
            .iter()
            .any(|event| event.cause == Some(Cause::Timeout) && event.phase == Some(Phase::Body)),
        "The real nested body stream must retain the failed boundary before recovery"
    );
    assert!(report.durable_completed_ms.is_none());
    verify_parts(&dir, &segments).await;
    fs::remove_dir_all(dir).await.unwrap();
}

async fn parts(total: u64, connections: usize) -> (PathBuf, Segments, ProbeResult) {
    let dir = std::env::temp_dir().join(format!("fetchrail-transfer-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).await.unwrap();
    let ranges = split_ranges(total, connections);
    let segments = segment_counters(&dir, &ranges).await.unwrap();
    let probe = ProbeResult {
        total_bytes: Some(total),
        accepts_ranges: true,
        suggested_file_name: None,
        validator: Some("\"fixture\"".into()),
        final_url: None,
    };
    (dir, segments, probe)
}

async fn verify_parts(dir: &Path, segments: &[SegmentCounter]) {
    for (index, segment) in segments.iter().enumerate() {
        let bytes = fs::read(dir.join(format!("{index}.part"))).await.unwrap();
        assert_eq!(bytes.len() as u64, segment.range.len());
        assert!(bytes.iter().all(|&byte| byte == 0x5a));
        assert_eq!(
            segment.downloaded.load(Ordering::Relaxed),
            segment.range.len()
        );
        assert!(!segment.active.load(Ordering::Relaxed));
    }
}

#[tokio::test]
async fn hash_authorized_mirrors_share_independent_ranges_without_overlapping_parts() {
    let total = 8 * 1024 * 1024;
    let primary = TestServer::new(total, "normal");
    let alternate = TestServer::new(total, "normal");
    let (dir, segments, mut probe) = parts(total, 8).await;
    probe.final_url = Some(primary.url.clone());
    let alternate_probe = ProbeResult {
        final_url: Some(alternate.url.clone()),
        ..probe.clone()
    };
    let task = task();
    *task.qualified_mirrors.lock().unwrap() = vec![
        mirrors::QualifiedMirror::fixture(primary.url.clone(), probe.clone(), 1),
        mirrors::QualifiedMirror::fixture(alternate.url.clone(), alternate_probe, 2),
    ];
    let client = download_client_builder().no_proxy().build().unwrap();
    DownloadManager::download_ranges(
        &client,
        &RateLimiter::new(0),
        &task,
        &CancellationToken::new(),
        &primary.url,
        &dir,
        &segments,
        &probe,
    )
    .await
    .unwrap();
    verify_parts(&dir, &segments).await;
    let sources = task.qualified_mirrors.lock().unwrap().clone();
    assert!(sources
        .iter()
        .all(|source| source.attempts.load(Ordering::Relaxed) > 0));
    assert!(primary.requests.lock().unwrap().len() > 0);
    assert!(alternate.requests.lock().unwrap().len() > 0);
    assert!(sources
        .iter()
        .all(|source| source.failures.load(Ordering::Relaxed) == 0));
    fs::remove_dir_all(&dir).await.unwrap();
}

#[tokio::test]
async fn mirror_tail_helpers_and_ordinary_fallback_keep_the_selected_source_identity() {
    for mode in ["mirror-tail", "mirror-tail-fallback"] {
        let total = 96 * 1024 * 1024;
        let primary = TestServer::new(total, "changed");
        let alternate = TestServer::new(total, mode);
        let (dir, _, mut probe) = parts(total, 4).await;
        probe.validator = Some("\"v1\"".into());
        probe.final_url = Some(primary.url.clone());
        let ranges = split_ranges(total, 4);
        prepare_parts(&dir, &probe, &ranges).await.unwrap();
        let segments = segment_counters(&dir, &ranges).await.unwrap();
        let task = task();
        // Exactly one qualified source: the changed primary is a sentinel,
        // not a failover target. A transient cohort gets one same-source fallback.
        *task.qualified_mirrors.lock().unwrap() = vec![mirrors::QualifiedMirror::fixture(
            alternate.url.clone(),
            ProbeResult {
                final_url: Some(alternate.url.clone()),
                ..probe.clone()
            },
            2,
        )];
        let client = download_client_builder().no_proxy().build().unwrap();
        tokio::time::timeout(
            Duration::from_secs(90),
            DownloadManager::download_ranges(
                &client,
                &RateLimiter::new(0),
                &task,
                &CancellationToken::new(),
                &primary.url,
                &dir,
                &segments,
                &probe,
            ),
        )
        .await
        .expect("A slow mirror must recover within the bounded fixture")
        .unwrap();
        let health = task.health.snapshot(false);
        assert!(
            health.tail.redistributions > 0,
            "The fixture must exercise tail sharing"
        );
        assert_eq!(
            health.tail.ordinary_fallbacks,
            u64::from(mode == "mirror-tail-fallback")
        );
        assert!(
            primary.requests.lock().unwrap().is_empty(),
            "Helpers and fallback must retain the selected mirror's URL and validator"
        );
        let bytes = fs::read(dir.join("0.part")).await.unwrap();
        assert_eq!(bytes.len() as u64, total);
        assert!(bytes.iter().all(|byte| *byte == 0x5a));
        for (index, range) in ranges.iter().enumerate() {
            let saved = part_checkpoint(&dir, index, range.len())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(saved.bytes, range.len());
            assert_eq!(
                saved.sha256,
                format!(
                    "{:x}",
                    Sha256::digest(&bytes[range.start as usize..=range.end as usize])
                )
            );
        }
        fs::remove_dir_all(dir).await.unwrap();
    }
}

#[tokio::test]
async fn mirror_tail_source_failures_use_remaining_mirror_budget() {
    for (mode, expected_cause) in [
        ("mirror-tail-changed", crate::health::Cause::SourceChanged),
        ("mirror-tail-invalid", crate::health::Cause::RangeInvalid),
        ("mirror-tail-ignore", crate::health::Cause::RangeIgnored),
        ("mirror-tail-forbidden", crate::health::Cause::Http4xx),
        ("mirror-tail-unavailable", crate::health::Cause::Http503),
    ] {
        let total = 96 * 1024 * 1024;
        let changing = TestServer::new(total, mode);
        let healthy = TestServer::new(total, "mirror-tail-healthy");
        let (dir, _, mut probe) = parts(total, 4).await;
        probe.validator = Some("\"v1\"".into());
        probe.final_url = Some(changing.url.clone());
        let ranges = split_ranges(total, 4);
        prepare_parts(&dir, &probe, &ranges).await.unwrap();
        let segments = segment_counters(&dir, &ranges).await.unwrap();
        let task = task();
        *task.qualified_mirrors.lock().unwrap() = vec![
            mirrors::QualifiedMirror::fixture(changing.url.clone(), probe.clone(), 1),
            mirrors::QualifiedMirror::fixture(
                healthy.url.clone(),
                ProbeResult {
                    final_url: Some(healthy.url.clone()),
                    ..probe.clone()
                },
                2,
            ),
        ];
        let client = download_client_builder().no_proxy().build().unwrap();
        tokio::time::timeout(
            Duration::from_secs(90),
            DownloadManager::download_ranges(
                &client,
                &RateLimiter::new(0),
                &task,
                &CancellationToken::new(),
                &changing.url,
                &dir,
                &segments,
                &probe,
            ),
        )
        .await
        .expect("A failed tail source must use the remaining ordinary mirror attempt")
        .unwrap();
        let health = task.health.snapshot(false);
        assert_eq!(
            health.tail.redistributions, 1,
            "Failover must not reset the one-shot handoff"
        );
        assert_eq!(
            health.tail.ordinary_fallbacks, 0,
            "A failed source must move to the qualified mirror without a same-source fallback"
        );
        assert!(health
            .causes
            .iter()
            .any(|(cause, count)| *cause == expected_cause && *count > 0));
        let sources = task.qualified_mirrors.lock().unwrap().clone();
        assert_eq!(sources[0].attempts.load(Ordering::Relaxed), 2);
        assert_eq!(sources[0].failures.load(Ordering::Relaxed), 1);
        assert_eq!(
            sources[1].attempts.load(Ordering::Relaxed),
            3,
            "Exactly one ordinary retry must be charged to the next qualified mirror"
        );
        assert_eq!(sources[1].failures.load(Ordering::Relaxed), 0);
        assert!(
            healthy
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|&(start, end)| start > 0 && start < ranges[0].len() && end == ranges[0].end),
            "Failover must append the validated parent prefix, not restart it"
        );
        let bytes = fs::read(dir.join("0.part")).await.unwrap();
        assert_eq!(bytes.len() as u64, total);
        assert!(bytes.iter().all(|byte| *byte == 0x5a));
        for (index, range) in ranges.iter().enumerate() {
            let saved = part_checkpoint(&dir, index, range.len())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(saved.bytes, range.len());
            assert_eq!(
                saved.sha256,
                format!(
                    "{:x}",
                    Sha256::digest(&bytes[range.start as usize..=range.end as usize])
                )
            );
        }
        fs::remove_dir_all(dir).await.unwrap();
    }
}

#[tokio::test]
async fn changed_alternative_validator_falls_back_without_using_invalid_response() {
    let total = 8 * 1024 * 1024;
    let primary = TestServer::new(total, "normal");
    let changed = TestServer::new(total, "changed");
    let (dir, segments, mut probe) = parts(total, 8).await;
    probe.final_url = Some(primary.url.clone());
    // Pretend the mirror changed its ETag after a successful probe, before
    // delivering the body. Invalid bytes must never reach part storage.
    let invalid_probe = ProbeResult {
        final_url: Some(changed.url.clone()),
        ..probe.clone()
    };
    let task = task();
    *task.qualified_mirrors.lock().unwrap() = vec![
        mirrors::QualifiedMirror::fixture(primary.url.clone(), probe.clone(), 1),
        mirrors::QualifiedMirror::fixture(changed.url.clone(), invalid_probe, 2),
    ];
    let client = download_client_builder().no_proxy().build().unwrap();
    DownloadManager::download_ranges(
        &client,
        &RateLimiter::new(0),
        &task,
        &CancellationToken::new(),
        &primary.url,
        &dir,
        &segments,
        &probe,
    )
    .await
    .unwrap();
    verify_parts(&dir, &segments).await;
    let sources = task.qualified_mirrors.lock().unwrap().clone();
    assert!(sources[1].failures.load(Ordering::Relaxed) > 0);
    assert!(sources[0].attempts.load(Ordering::Relaxed) >= 4);
    fs::remove_dir_all(&dir).await.unwrap();
}

#[tokio::test]
async fn identical_mirror_metadata_cannot_publish_mixed_bytes_without_matching_sha256() {
    let total = 4 * 1024 * 1024;
    let trusted = TestServer::new(total, "normal");
    let malicious = TestServer::new(total, "corrupt");
    let (dir, segments, mut probe) = parts(total, 4).await;
    probe.final_url = Some(trusted.url.clone());
    // Deliberately identical length, ranges and validator text: none of these
    // proves equivalence across two different HTTP origins.
    let fake_matching = ProbeResult {
        final_url: Some(malicious.url.clone()),
        ..probe.clone()
    };
    let task = task();
    *task.qualified_mirrors.lock().unwrap() = vec![
        mirrors::QualifiedMirror::fixture(trusted.url.clone(), probe.clone(), 1),
        mirrors::QualifiedMirror::fixture(malicious.url.clone(), fake_matching, 2),
    ];
    let client = download_client_builder().no_proxy().build().unwrap();
    DownloadManager::download_ranges(
        &client,
        &RateLimiter::new(0),
        &task,
        &CancellationToken::new(),
        &trusted.url,
        &dir,
        &segments,
        &probe,
    )
    .await
    .unwrap();
    let staged = dir.join("staged-not-published.bin");
    let mut output = fs::File::create(&staged).await.unwrap();
    for index in 0..segments.len() {
        let bytes = fs::read(dir.join(format!("{index}.part"))).await.unwrap();
        output.write_all(&bytes).await.unwrap();
    }
    output.flush().await.unwrap();
    drop(output);
    let publisher_checksum = format!("{:x}", Sha256::digest(vec![0x5a; total as usize]));
    assert!(
        verify_file_hash(&staged, &publisher_checksum, &CancellationToken::new()).is_err(),
        "A combined file with one corrupt mirror must fail the publication checksum"
    );
    assert!(fs::metadata(&staged).await.unwrap().len() == total);
    fs::remove_dir_all(dir).await.unwrap();
}

// A browser-owned full response keeps streaming as worker 0 while range
// workers ask for the rest. A valid 206 splits the file; any refusal, however
// slow, leaves the original response to finish it, so a single-use URL is never
// requested twice for the same bytes.
#[tokio::test]
async fn browser_handoff_grows_from_the_original_stream_and_never_loses_it() {
    let total = 4 * 1024 * 1024;
    for (mode, splits) in [
        ("normal", true),
        ("ignore", true),
        ("invalid", true),
        ("handoff-range-denied", true),
        ("handoff-drop-after-refusal", true),
        ("handoff-range-changed", true),
        ("handoff-range-slow", true),
        ("handoff-range-throttled", true),
        ("handoff-no-validator", false),
        ("handoff-no-ranges", false),
    ] {
        let server = TestServer::new(total, mode);
        let client = download_client_builder().no_proxy().build().unwrap();
        let task = task();
        let cancel = CancellationToken::new();
        let full = send_admitted(
            &client,
            client
                .get(server.url.clone())
                .header(ACCEPT_ENCODING, "identity"),
            &cancel,
            Some(&task.health),
            #[cfg(feature = "test-tools")]
            None,
        )
        .await
        .unwrap();
        let verified = ProbeResult {
            total_bytes: Some(total),
            accepts_ranges: false,
            suggested_file_name: None,
            validator: representation_validator(full.0.headers()),
            final_url: Some(full.0.url().clone()),
        };
        let primary = grow::Primary::new(full, false);
        let planned = browser_ranges::plan(verified, &primary);
        assert_eq!(planned.accepts_ranges, splits, "{mode}");
        *task.prefetched.lock().unwrap() = Some(primary);

        let dir = std::env::temp_dir().join(format!("fetchrail-handoff-{}", Uuid::new_v4()));
        let ranges = split_ranges(total, if splits { 4 } else { 1 });
        prepare_parts(&dir, &planned, &ranges).await.unwrap();
        let segments = segment_counters(&dir, &ranges).await.unwrap();
        let started = Instant::now();
        DownloadManager::download_ranges(
            &client,
            &RateLimiter::new(0),
            &task,
            &cancel,
            &server.url,
            &dir,
            &segments,
            &planned,
        )
        .await
        .unwrap_or_else(|error| panic!("{mode}: {error}"));
        verify_parts(&dir, &segments).await;
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{mode}: a refusal must not wait for slow or throttled range workers"
        );
        assert!(task.prefetched.lock().unwrap().is_none(), "{mode}");
        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(
            requests
                .iter()
                .filter(|served| **served == (0, total - 1))
                .count(),
            1,
            "{mode}: the original response is the only full-body request"
        );
        if mode == "normal" {
            assert_eq!(
                requests.len(),
                4,
                "worker 0 stops at its boundary: {requests:?}"
            );
        }
        fs::remove_dir_all(dir).await.unwrap();
    }
}

async fn waiting_capture(client: &Client, server: &TestServer) -> Arc<DownloadTask> {
    let task = task();
    task.record.write().await.status = DownloadStatus::Paused;
    let response = send_admitted(
        client,
        client
            .get(server.url.clone())
            .header(ACCEPT_ENCODING, "identity"),
        &CancellationToken::new(),
        None,
        #[cfg(feature = "test-tools")]
        None,
    )
    .await
    .unwrap();
    *task.prefetched.lock().unwrap() = Some(grow::Primary::new(response, false));
    task
}

// A manual start's first GET streams as worker 0. On a server slow to answer
// GETs a HEAD describes the file after a moment, so range workers start without
// waiting; worker 0 takes the GET when it answers, if it answers for the URL,
// length and validator the HEAD gave, and otherwise requests its range itself.
// A prompt GET sends no HEAD, and neither does a URL whose name only the GET
// could give.
#[tokio::test]
async fn a_slow_first_get_lets_a_head_describe_the_file() {
    let client = download_client_builder().no_proxy().build().unwrap();
    let health = Arc::new(crate::health::Health::default());
    let cancel = CancellationToken::new();

    let server = TestServer::new(64 * 1024, "probe-slow-get");
    let started = Instant::now();
    let (probe, primary) =
        DownloadManager::first_or_head(&client, &server.url, None, health.clone())
            .await
            .unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(1200),
        "the HEAD answered before the GET"
    );
    assert_eq!(probe.total_bytes, Some(64 * 1024));
    assert!(probe.accepts_ranges && probe.validator.is_some());
    let Some(grow::Primary {
        response: grow::FirstResponse::Pending(first),
        ..
    }) = primary
    else {
        panic!("worker 0 waits for the GET");
    };
    let (response, _, proven) = first.arrive(&probe, &cancel).await.unwrap().unwrap();
    assert_eq!(response.0.status(), StatusCode::PARTIAL_CONTENT);
    assert!(proven);

    let (mut elsewhere, primary) =
        DownloadManager::first_or_head(&client, &server.url, None, health.clone())
            .await
            .unwrap();
    let Some(grow::Primary {
        response: grow::FirstResponse::Pending(first),
        ..
    }) = primary
    else {
        panic!("worker 0 waits for the GET");
    };
    elsewhere.final_url = Some(server.url.join("elsewhere.bin").unwrap());
    assert!(
        first.arrive(&elsewhere, &cancel).await.unwrap().is_none(),
        "a GET answered from another URL is not used"
    );

    let unnamed = server.url.join("download").unwrap();
    let (_, primary) = DownloadManager::first_or_head(&client, &unnamed, None, health.clone())
        .await
        .unwrap();
    assert!(
        matches!(
            primary,
            Some(grow::Primary {
                response: grow::FirstResponse::Ready(_),
                ..
            })
        ),
        "only the GET can name this file"
    );

    let server = TestServer::new(64 * 1024, "normal");
    let (_, primary) = DownloadManager::first_or_head(&client, &server.url, None, health)
        .await
        .unwrap();
    assert!(matches!(
        primary,
        Some(grow::Primary {
            response: grow::FirstResponse::Ready(_),
            ..
        })
    ));
    tokio::time::sleep(HEAD_AFTER * 2).await;
    assert_eq!(server.requests.lock().unwrap().len(), 1, "no HEAD");
}

// A capture waiting for its prompt keeps its verified response, and with it an
// origin and a global permit. Waiting prompts hold at most a quarter of either
// budget and never an origin's last permit. A prompt never gives its response
// up: one beyond the caps is refused, so its download stays in the browser.
// Page-batch items waiting to start release their oldest responses instead.
#[tokio::test]
async fn waiting_prompts_keep_their_responses_and_refuse_beyond_the_caps() {
    let server = TestServer::new(64 * 1024, "normal");
    let client = download_client_builder().no_proxy().build().unwrap();
    let held = |task: &Arc<DownloadTask>| task.prefetched.lock().unwrap().is_some();
    let pins = prompt_pins::PromptPins::default();

    // An origin limit of 8 lets waiting prompts hold 2 of its permits.
    let mut first = Vec::new();
    for expected in [true, true, false] {
        let task = waiting_capture(&client, &server).await;
        assert_eq!(
            pins.pin(&task, "https://one.test".into(), 8, true, None)
                .await,
            expected
        );
        first.push(task);
    }
    assert!(
        held(&first[0]) && held(&first[1]),
        "a waiting prompt keeps its response"
    );

    // A started download owns its response and no longer counts as waiting.
    first[1].record.write().await.status = DownloadStatus::Downloading;
    let next = waiting_capture(&client, &server).await;
    assert!(
        pins.pin(&next, "https://one.test".into(), 8, true, None)
            .await
    );
    assert!(held(&first[0]) && held(&first[1]) && held(&next));

    // With one request per origin, no prompt waits: it would stall the site.
    let lone = waiting_capture(&client, &server).await;
    assert!(
        !pins
            .pin(&lone, "https://two.test".into(), 1, true, None)
            .await
    );
    assert!(!pins.reserve("lone", "https://two.test", 1, None).await);

    // At most 16 across all origins.
    let pins = prompt_pins::PromptPins::default();
    let (mut tasks, mut many) = (Vec::new(), Vec::new());
    for index in 0..17 {
        let task = waiting_capture(&client, &server).await;
        many.push(
            pins.pin(&task, format!("https://site-{index}.test"), 32, true, None)
                .await,
        );
        tasks.push(task);
    }
    assert_eq!(many.iter().filter(|&&admitted| admitted).count(), 16);
    assert!(!many[16], "the newest prompt beyond the cap is refused");
    assert!(tasks[..16].iter().all(held));

    // Batch items release their oldest responses and never displace a prompt.
    let pins = prompt_pins::PromptPins::default();
    let prompt = waiting_capture(&client, &server).await;
    assert!(
        pins.pin(&prompt, "https://three.test".into(), 8, true, None)
            .await
    );
    let mut batch = Vec::new();
    for _ in 0..3 {
        let task = waiting_capture(&client, &server).await;
        assert!(
            pins.pin(&task, "https://three.test".into(), 8, false, None)
                .await
        );
        batch.push(task);
    }
    assert!(held(&prompt));
    assert_eq!(
        batch.iter().map(held).collect::<Vec<_>>(),
        [false, false, true]
    );
    let second = waiting_capture(&client, &server).await;
    assert!(
        pins.pin(&second, "https://three.test".into(), 8, true, None)
            .await
    );
    assert!(held(&prompt) && held(&second) && !held(&batch[2]));
}

// A caught download reserves its prompt's place before the browser pauses it
// and before the verification GET, so a capture beyond the caps is refused
// before either. A place counts like a waiting prompt, the capture's own pin
// uses it, and the extension's place expires.
#[tokio::test]
async fn prompt_places_are_reserved_before_the_pause_and_the_get() {
    let server = TestServer::new(64 * 1024, "normal");
    let client = download_client_builder().no_proxy().build().unwrap();
    let pins = prompt_pins::PromptPins::default();
    let site = "https://one.test";
    let later = Some(std::time::Instant::now() + Duration::from_secs(60));

    // An origin limit of 8 leaves room for two prompts.
    assert!(pins.reserve("a:0", site, 8, later).await);
    assert!(pins.reserve("b:0", site, 8, None).await);
    assert!(
        !pins.reserve("c:0", site, 8, None).await,
        "refused before any request"
    );
    assert!(
        pins.reserve("a:0", site, 8, None).await,
        "the app keeps the extension's place"
    );

    let unreserved = waiting_capture(&client, &server).await;
    assert!(!pins.pin(&unreserved, site.into(), 8, true, None).await);
    let a = waiting_capture(&client, &server).await;
    assert!(pins.pin(&a, site.into(), 8, true, Some("a:0")).await);
    assert!(
        !pins.reserve("c:0", site, 8, None).await,
        "a pinned prompt still counts"
    );

    // A released place, or an expired one, frees its room.
    pins.release("b:0");
    assert!(
        pins.reserve("c:0", site, 8, Some(std::time::Instant::now()))
            .await
    );
    assert!(
        pins.reserve("d:0", site, 8, None).await,
        "the expired place no longer counts"
    );
    assert!(!pins.reserve("e:0", site, 8, None).await);
}

// A place is reserved for the site the capture asked, but a redirect can hand
// the verified response, and its permit, to another site. The pin counts
// against the site that answered, so redirected prompts never hold all of its
// permits.
#[tokio::test]
async fn a_redirected_capture_fits_the_caps_of_the_site_that_answered() {
    let server = TestServer::new(64 * 1024, "normal");
    let client = download_client_builder().no_proxy().build().unwrap();
    let pins = prompt_pins::PromptPins::default();
    let (asked, answered) = ("https://downloads.test", "https://cdn.test");

    // An origin limit of 4 leaves room for one prompt per site.
    let first = waiting_capture(&client, &server).await;
    assert!(pins.reserve("a:0", asked, 4, None).await);
    assert!(
        pins.pin(&first, answered.into(), 4, true, Some("a:0"))
            .await
    );
    let second = waiting_capture(&client, &server).await;
    assert!(
        pins.reserve("b:0", asked, 4, None).await,
        "the asked site holds nothing"
    );
    assert!(
        !pins
            .pin(&second, answered.into(), 4, true, Some("b:0"))
            .await,
        "the answering site's share is full"
    );
}

// 204 is a success status with no file. The first response must refuse it
// instead of publishing an empty file.
#[tokio::test]
async fn a_no_content_first_response_is_rejected() {
    let server = TestServer::new(1024, "no-content");
    let client = download_client_builder().no_proxy().build().unwrap();
    for open in [true, false] {
        let result = DownloadManager::first_response(&client, &server.url, None, None, open).await;
        assert!(
            matches!(result, Err(EngineError::Http(StatusCode::NO_CONTENT))),
            "open: {open}"
        );
    }
}

// A manual start sends one GET. A 206 to `bytes=0-` both probes the file and
// becomes worker 0's stream; a server that ignores ranges serves the whole file
// on that same response.
#[tokio::test]
async fn a_fresh_start_streams_its_probe_response_as_the_first_range() {
    let total = 4 * 1024 * 1024;
    for (mode, splits) in [("normal", true), ("ignore", false)] {
        let server = TestServer::new(total, mode);
        let client = download_client_builder().no_proxy().build().unwrap();
        let (probe, primary) =
            DownloadManager::first_response(&client, &server.url, None, None, true)
                .await
                .unwrap();
        assert_eq!(probe.accepts_ranges, splits, "{mode}");
        assert_eq!(probe.total_bytes, Some(total), "{mode}");
        let primary = primary.expect("the probe response is kept open");
        assert_eq!(primary.proven, splits, "{mode}");
        let task = task();
        *task.prefetched.lock().unwrap() = Some(primary);
        let dir = std::env::temp_dir().join(format!("fetchrail-first-{}", Uuid::new_v4()));
        let ranges = split_ranges(total, if splits { 4 } else { 1 });
        prepare_parts(&dir, &probe, &ranges).await.unwrap();
        let segments = segment_counters(&dir, &ranges).await.unwrap();
        DownloadManager::download_ranges(
            &client,
            &RateLimiter::new(0),
            &task,
            &CancellationToken::new(),
            &server.url,
            &dir,
            &segments,
            &probe,
        )
        .await
        .unwrap();
        verify_parts(&dir, &segments).await;
        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests[0], (0, total - 1), "{mode}");
        assert_eq!(
            requests.len(),
            if splits { 4 } else { 1 },
            "{mode}: {requests:?}"
        );
        fs::remove_dir_all(dir).await.unwrap();
    }
}

// A chunked first response that runs past its Content-Range must not complete
// the file with only the advertised prefix, even with one range and no hash.
#[tokio::test]
async fn an_overlong_first_response_fails_instead_of_completing() {
    let total = 1024 * 1024;
    let server = TestServer::new(total, "overlong");
    let client = download_client_builder().no_proxy().build().unwrap();
    let (probe, primary) = DownloadManager::first_response(&client, &server.url, None, None, true)
        .await
        .unwrap();
    let task = task();
    *task.prefetched.lock().unwrap() = primary;
    let dir = std::env::temp_dir().join(format!("fetchrail-overlong-{}", Uuid::new_v4()));
    let ranges = split_ranges(total, 1);
    prepare_parts(&dir, &probe, &ranges).await.unwrap();
    let segments = segment_counters(&dir, &ranges).await.unwrap();
    let result = DownloadManager::download_ranges(
        &client,
        &RateLimiter::new(0),
        &task,
        &CancellationToken::new(),
        &server.url,
        &dir,
        &segments,
        &probe,
    )
    .await;
    assert!(
        result.is_err(),
        "an overlong body must not complete: {result:?}"
    );
    let resume_probe = DownloadManager::probe_with_client(&client, &server.url, None, None)
        .await
        .unwrap();
    prepare_parts(&dir, &resume_probe, &ranges).await.unwrap();
    let resumed = segment_counters(&dir, &ranges).await.unwrap();
    assert!(resumed[0].downloaded.load(Ordering::Relaxed) < total);
    assert!(
        DownloadManager::download_ranges(
            &client,
            &RateLimiter::new(0),
            &task,
            &CancellationToken::new(),
            &server.url,
            &dir,
            &resumed,
            &resume_probe,
        )
        .await
        .is_err(),
        "Resume must reject the same overlong response"
    );
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn manual_start_falls_back_to_bounded_ranges() {
    let total = 1024 * 1024;
    let server = TestServer::new(total, "bounded-only");
    let client = download_client_builder().no_proxy().build().unwrap();
    let (probe, primary) = DownloadManager::first_or_head(
        &client,
        &server.url,
        None,
        Arc::new(crate::health::Health::default()),
    )
    .await
    .unwrap();
    assert_eq!(probe.total_bytes, Some(total));
    assert!(probe.accepts_ranges);
    assert!(primary.is_none());
    let dir = std::env::temp_dir().join(format!("fetchrail-bounded-{}", Uuid::new_v4()));
    let ranges = split_ranges(total, 1);
    prepare_parts(&dir, &probe, &ranges).await.unwrap();
    let segments = segment_counters(&dir, &ranges).await.unwrap();
    DownloadManager::download_ranges(
        &client,
        &RateLimiter::new(0),
        &task(),
        &CancellationToken::new(),
        &server.url,
        &dir,
        &segments,
        &probe,
    )
    .await
    .unwrap();
    verify_parts(&dir, &segments).await;
    fs::remove_dir_all(dir).await.unwrap();
}

// kernel.org's shape: a known length and an old Last-Modified, with no ETag and
// no Content-Disposition. The date is a strong validator, so the file splits,
// and every range repeats the date and exact Content-Range checks.
#[tokio::test]
async fn an_old_last_modified_date_splits_and_rejects_a_changed_range() {
    let total = 4 * 1024 * 1024;
    for (mode, intact) in [("lastmod", true), ("lastmod-changed", false)] {
        let server = TestServer::new(total, mode);
        let client = download_client_builder().no_proxy().build().unwrap();
        let probe = DownloadManager::probe_with_client(&client, &server.url, None, None)
            .await
            .unwrap();
        assert_eq!(
            probe.validator,
            Some("Mon, 01 Jan 2024 00:00:00 GMT".into())
        );
        assert!(probe.accepts_ranges, "{mode}");
        assert_eq!(probe.total_bytes, Some(total));
        let dir = std::env::temp_dir().join(format!("fetchrail-lastmod-{}", Uuid::new_v4()));
        let ranges = split_ranges(total, 4);
        prepare_parts(&dir, &probe, &ranges).await.unwrap();
        let segments = segment_counters(&dir, &ranges).await.unwrap();
        let result = DownloadManager::download_ranges(
            &client,
            &RateLimiter::new(0),
            &task(),
            &CancellationToken::new(),
            &server.url,
            &dir,
            &segments,
            &probe,
        )
        .await;
        if intact {
            result.unwrap();
            verify_parts(&dir, &segments).await;
        } else {
            assert!(
                matches!(
                    result,
                    Err(EngineError::Observed(
                        crate::health::Cause::SourceChanged,
                        _
                    ))
                ),
                "A range with a different Last-Modified is a different file"
            );
        }
        fs::remove_dir_all(dir).await.unwrap();
    }
}

#[tokio::test]
async fn a_get_validator_enables_ranges_with_or_without_a_head_filename() {
    for mode in ["probe-get-validator", "probe-get-validator-head-name"] {
        let total = 1024 * 1024;
        let server = TestServer::new(total, mode);
        let client = download_client_builder().no_proxy().build().unwrap();
        let probe = DownloadManager::probe_with_client(&client, &server.url, None, None)
            .await
            .unwrap();
        assert_eq!(probe.total_bytes, Some(total));
        assert_eq!(probe.validator, Some("\"fixture\"".into()));
        assert!(probe.accepts_ranges);
        // The fixture records served ranges synchronously; its stdout reader is asynchronous.
        let stats: serde_json::Value = client
            .get(server.url.join("/stats").unwrap())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let served = stats["served"].as_array().unwrap();
        let served_probe = served
            .iter()
            .any(|visit| visit["start"].as_u64() == Some(0) && visit["end"].as_u64() == Some(0));
        assert!(served_probe, "{mode} should serve the one-byte GET probe");
    }
}

#[tokio::test]
async fn changed_get_metadata_does_not_inherit_the_heads_length_or_name() {
    let total = 1024 * 1024;
    let server = TestServer::new(total, "probe-head-changed");
    let client = download_client_builder().no_proxy().build().unwrap();
    let probe = DownloadManager::probe_with_client(&client, &server.url, None, None)
        .await
        .unwrap();
    assert_eq!(probe.total_bytes, Some(total));
    assert_eq!(probe.validator, Some("\"fixture\"".into()));
    assert!(probe.accepts_ranges);
    assert_eq!(probe.suggested_file_name, None);
}

#[tokio::test]
async fn anonymous_ranges_reuse_the_probed_route_without_repeating_redirects() {
    let total = 1024 * 1024;
    let server = TestServer::new(total, "redirect-anonymous");
    let client = download_client_builder().no_proxy().build().unwrap();
    let probe = DownloadManager::probe_with_client(&client, &server.url, None, None)
        .await
        .unwrap();
    let stats: serde_json::Value = client
        .get(server.url.join("/stats").unwrap())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let redirects = stats["redirects"].as_u64().unwrap();
    assert!(redirects > 0);
    let (dir, segments, _) = parts(total, 4).await;
    DownloadManager::download_ranges(
        &client,
        &RateLimiter::new(0),
        &task(),
        &CancellationToken::new(),
        &server.url,
        &dir,
        &segments,
        &probe,
    )
    .await
    .unwrap();
    verify_parts(&dir, &segments).await;
    let stats: serde_json::Value = client
        .get(server.url.join("/stats").unwrap())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stats["redirects"].as_u64(), Some(redirects));
    let context: BrowserRequestContext = serde_json::from_value(json!({
        "cookie": "private-session",
    }))
    .unwrap();
    assert_eq!(
        transfer_request_url(&server.url, &probe, Some(&context)),
        &server.url
    );
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
#[ignore = "local throughput comparison; controlled loopback speed, not a CI pass/fail assertion"]
async fn mirror_vs_single_source_throughput_baseline() {
    let total = 32 * 1024 * 1024;
    for number_of_sources in [1, 2] {
        let servers = (0..number_of_sources)
            .map(|_| TestServer::new(total, "slow-group"))
            .collect::<Vec<_>>();
        let (dir, segments, mut probe) = parts(total, 8).await;
        probe.final_url = Some(servers[0].url.clone());
        let task = task();
        if number_of_sources == 2 {
            *task.qualified_mirrors.lock().unwrap() = servers
                .iter()
                .enumerate()
                .map(|(index, server)| {
                    mirrors::QualifiedMirror::fixture(
                        server.url.clone(),
                        ProbeResult {
                            final_url: Some(server.url.clone()),
                            ..probe.clone()
                        },
                        index + 1,
                    )
                })
                .collect();
        }
        let started = Instant::now();
        let client = download_client_builder().no_proxy().build().unwrap();
        DownloadManager::download_ranges(
            &client,
            &RateLimiter::new(0),
            &task,
            &CancellationToken::new(),
            &servers[0].url,
            &dir,
            &segments,
            &probe,
        )
        .await
        .unwrap();
        verify_parts(&dir, &segments).await;
        eprintln!("Mirror benchmark: sources={number_of_sources}, bytes={total}, elapsed_ms={}, throughput_mib_s={:.2}",
            started.elapsed().as_millis(), total as f64 / 1024.0 / 1024.0 / started.elapsed().as_secs_f64());
        fs::remove_dir_all(&dir).await.unwrap();
    }
}

#[tokio::test]
async fn rejected_cached_route_replays_the_original_route_with_the_same_range_identity() {
    let total = 1024 * 1024;
    let server = TestServer::new(total, "redirect-expired");
    let client = download_client_builder().no_proxy().build().unwrap();
    let (dir, segments, mut probe) = parts(total, 4).await;
    probe.final_url = Some(server.url.join("/destination").unwrap());
    DownloadManager::download_ranges(
        &client,
        &RateLimiter::new(0),
        &task(),
        &CancellationToken::new(),
        &server.url,
        &dir,
        &segments,
        &probe,
    )
    .await
    .unwrap();
    verify_parts(&dir, &segments).await;
    let stats: serde_json::Value = client
        .get(server.url.join("/stats").unwrap())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(stats["redirects"].as_u64().unwrap() > 0);
    assert!(stats["redirects"].as_u64().unwrap() <= 4);
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn shared_http2_failures_keep_validated_prefixes_and_the_range_attempt_budget() {
    // In the "always" mode every range fails together and none completes, so
    // nothing is requeued.
    for (mode, failures) in [
        ("h2-reset-once", 1),
        ("h2-reset-always", RANGE_ATTEMPTS as u64),
    ] {
        let total = 128 * 1024 * 1024;
        let server = TestServer::new(total, mode);
        let (dir, _, mut probe) = parts(total, 16).await;
        probe.final_url = Some(server.url.clone());
        let ranges = split_ranges(total, 16);
        prepare_parts(&dir, &probe, &ranges).await.unwrap();
        let segments = segment_counters(&dir, &ranges).await.unwrap();
        let client = download_client_builder()
            .no_proxy()
            .add_root_certificate(
                reqwest::Certificate::from_pem(include_bytes!("fixtures/localhost-ca.pem"))
                    .unwrap(),
            )
            .build()
            .unwrap();
        let head = client.head(server.url.clone()).send().await.unwrap();
        assert_eq!(head.version(), reqwest::Version::HTTP_2);
        drop(head);
        let job = task();
        job.record.write().await.connections = 16;
        let transfer = async {
            DownloadManager::download_ranges(
                &client,
                &RateLimiter::new(0),
                &job,
                &CancellationToken::new(),
                &server.url,
                &dir,
                &segments,
                &probe,
            )
            .await
        };
        let interrupt = async {
            for attempt in 1..=failures {
                loop {
                    if segments
                        .iter()
                        .all(|s| s.downloaded.load(Ordering::Relaxed) >= attempt * 128 * 1024)
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let reset = client
                    .get(server.url.join("/reset").unwrap())
                    .send()
                    .await
                    .unwrap();
                assert_eq!(reset.status(), StatusCode::OK);
                reset.bytes().await.unwrap();
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::pin!(transfer);
            // A failed connection can exhaust retries before the next prefix arrives.
            tokio::select! {
                result = &mut transfer => result,
                _ = interrupt => transfer.await,
            }
        })
        .await
        .expect("Correlated HTTP/2 failures must recover or exhaust the existing budget");
        if failures == 1 {
            result.unwrap();
            assert_eq!(
                completed_shared_hashes(&dir, total)
                    .await
                    .unwrap()
                    .unwrap()
                    .len(),
                16
            );
        } else {
            assert!(matches!(result, Err(EngineError::Request(_))));
        }
        let stats: serde_json::Value = client
            .get(server.url.join("/stats").unwrap())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(stats["resets"], failures);
        assert!(stats["peak"].as_u64().unwrap() <= 16);
        let initial_sessions: HashSet<_> = stats["requests"]
            .as_array()
            .unwrap()
            .iter()
            .take(16)
            .map(|request| request["session"].as_u64().unwrap())
            .collect();
        assert_eq!(
            initial_sessions.len(),
            1,
            "The initial failure must affect sixteen streams on one socket"
        );
        assert!(stats["resetGroups"]
            .as_array()
            .unwrap()
            .iter()
            .all(|group| group["active"] == 16));
        let requests = server.requests.lock().unwrap().clone();
        // Each range makes one request per failure, plus the one that completes.
        let per_range = if failures == 1 { 2 } else { failures as usize };
        assert_eq!(requests.len(), 16 * per_range);
        let data = fs::read(dir.join("0.part")).await.unwrap();
        assert_eq!(data.len() as u64, total);
        if failures == 1 {
            assert!(data.iter().all(|&byte| byte == 0x5a));
        }
        for (index, segment) in segments.iter().enumerate() {
            let visits: Vec<_> = requests
                .iter()
                .filter(|(_, end)| *end == segment.range.end)
                .collect();
            assert_eq!(visits.len(), per_range);
            assert_eq!(visits[0].0, segment.range.start);
            for pair in visits.windows(2) {
                assert!(pair[0].0 < pair[1].0 && pair[1].0 <= segment.range.end);
            }
            let checkpoint: PartCheckpoint = serde_json::from_slice(
                &fs::read(dir.join(format!("{index}.progress.json")))
                    .await
                    .unwrap(),
            )
            .unwrap();
            let bytes = &data
                [segment.range.start as usize..(segment.range.start + checkpoint.bytes) as usize];
            assert!(bytes.iter().all(|&byte| byte == 0x5a));
            assert_eq!(checkpoint.bytes, segment.downloaded.load(Ordering::Relaxed));
            assert_eq!(checkpoint.sha256, format!("{:x}", Sha256::digest(bytes)));
        }
        fs::remove_dir_all(dir).await.unwrap();
    }
}

#[tokio::test]
async fn micro_range_manifest_resumes_exact_prefixes_and_keeps_legacy_bounds() {
    let total = 40 * 1024 * 1024;
    let server = TestServer::new(total, "validated-slow");
    let (dir, _, mut probe) = parts(total, 40).await;
    probe.validator = Some("\"v1\"".into());
    probe.final_url = Some(server.url.clone());
    let ranges = split_ranges(total, 40);
    prepare_parts(&dir, &probe, &ranges).await.unwrap();
    let saved = fs::read(dir.join("transfer.json")).await.unwrap();
    let mut manifest: PartManifest = serde_json::from_slice(&saved).unwrap();
    assert_eq!(manifest.version, 2);
    assert!(valid_manifest_ranges(&manifest, total));
    manifest.version = 1;
    assert!(!valid_manifest_ranges(&manifest, total));
    manifest.version = 2;
    manifest.ranges[1].start -= 1;
    assert!(!valid_manifest_ranges(&manifest, total));
    let job = task();
    let client = download_client_builder().no_proxy().build().unwrap();
    let limiter = RateLimiter::new(0);
    let segments = segment_counters(&dir, &ranges).await.unwrap();
    let cancel = CancellationToken::new();
    let (result, _) = tokio::join!(
        DownloadManager::download_ranges(
            &client,
            &limiter,
            &job,
            &cancel,
            &server.url,
            &dir,
            &segments,
            &probe
        ),
        async {
            let deadline = Instant::now() + Duration::from_secs(10);
            while segments
                .iter()
                .map(|s| s.downloaded.load(Ordering::Relaxed))
                .sum::<u64>()
                < 128 * 1024
            {
                assert!(
                    Instant::now() < deadline,
                    "The fixture must receive a real prefix before cancellation"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            cancel.cancel();
        }
    );
    assert!(matches!(result, Err(EngineError::Cancelled)));
    let prefixes: Vec<_> = segments
        .iter()
        .map(|s| s.downloaded.load(Ordering::Relaxed))
        .collect();
    assert!(prefixes.iter().any(|b| *b > 0));
    prepare_parts(&dir, &probe, &ranges).await.unwrap();
    assert_eq!(fs::read(dir.join("transfer.json")).await.unwrap(), saved);
    job.record.write().await.connections = 2;
    let resumed = segment_counters(&dir, &ranges).await.unwrap();
    DownloadManager::download_ranges(
        &client,
        &limiter,
        &job,
        &CancellationToken::new(),
        &server.url,
        &dir,
        &resumed,
        &probe,
    )
    .await
    .unwrap();
    let data = fs::read(dir.join("0.part")).await.unwrap();
    assert_eq!(data.len(), total as usize);
    assert!(data.iter().all(|b| *b == 0x5a));
    let hashes = completed_shared_hashes(&dir, total).await.unwrap().unwrap();
    let identity = open_publication_file(&dir.join("0.part")).unwrap().0;
    let verified = verify_scanned_publication(
        &dir.join("0.part"),
        &identity,
        total,
        &saved,
        Some(hashes),
        None,
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(verified.range_sha256.len(), 40);
    drop(verified);
    let requested = server.requests.lock().unwrap();
    for (range, prefix) in ranges.iter().zip(prefixes) {
        if prefix > 0 && prefix < range.len() {
            assert!(requested.contains(&(range.start + prefix, range.end)));
        }
    }
    drop(requested);
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn queued_ranges_keep_worker_ceiling_and_permits_across_successive_claims() {
    let total = 128 * 1024 * 1024;
    let expected = format!("{:x}", Sha256::digest(vec![0x5a; total as usize]));
    for workers in [1, 4, 8, 16, 32] {
        let planned = (workers * 2).min(32);
        let server = TestServer::new(total, "uniform");
        let (dir, _, mut probe) = parts(total, planned).await;
        probe.final_url = Some(server.url.clone());
        let ranges = split_ranges(total, planned);
        prepare_parts(&dir, &probe, &ranges).await.unwrap();
        let segments = segment_counters(&dir, &ranges).await.unwrap();
        let job = task();
        job.record.write().await.connections = workers;
        let policy = crate::performance::LivePolicy::new(workers, workers, 1024 * 1024);
        *job.performance.lock().unwrap() = Some(policy.clone());
        DownloadManager::download_ranges(
            &download_client_builder().no_proxy().build().unwrap(),
            &RateLimiter::new(0),
            &job,
            &CancellationToken::new(),
            &server.url,
            &dir,
            &segments,
            &probe,
        )
        .await
        .unwrap();
        let stats: serde_json::Value = reqwest::get(server.url.join("/stats").unwrap())
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(stats["peak"].as_u64().unwrap() <= workers as u64);
        assert_eq!(stats["served"].as_array().unwrap().len(), planned);
        assert_eq!(
            policy.generation.load(Ordering::Acquire),
            2 * workers as u64,
            "Chunk completion must not invalidate every live-policy window"
        );
        assert_eq!(
            format!(
                "{:x}",
                Sha256::digest(fs::read(dir.join("0.part")).await.unwrap())
            ),
            expected
        );
        assert_eq!(
            completed_shared_hashes(&dir, total)
                .await
                .unwrap()
                .unwrap()
                .len(),
            planned
        );
        fs::remove_dir_all(dir).await.unwrap();
    }
}

#[tokio::test]
async fn drained_group_recovers_each_slow_range_once_from_its_prefix() {
    let total = 64 * 1024 * 1024;
    let server = TestServer::new(total, "slow-group");
    let (dir, _, mut probe) = parts(total, 8).await;
    probe.final_url = Some(server.url.clone());
    let ranges = split_ranges(total, 8);
    prepare_parts(&dir, &probe, &ranges).await.unwrap();
    let segments = segment_counters(&dir, &ranges).await.unwrap();
    let job = task();
    job.record.write().await.connections = 8;
    DownloadManager::download_ranges(
        &download_client_builder().no_proxy().build().unwrap(),
        &RateLimiter::new(0),
        &job,
        &CancellationToken::new(),
        &server.url,
        &dir,
        &segments,
        &probe,
    )
    .await
    .unwrap();
    let requests = server.requests.lock().unwrap();
    for (index, range) in ranges.iter().enumerate() {
        let visits: Vec<_> = requests
            .iter()
            .filter(|(_, end)| *end == range.end)
            .collect();
        assert_eq!(visits.len(), if index < 3 { 2 } else { 1 });
        assert_eq!(visits[0].0, range.start);
        if index < 3 {
            assert!(visits[1].0 > range.start && visits[1].0 <= range.end);
        }
    }
    drop(requests);
    let data = fs::read(dir.join("0.part")).await.unwrap();
    assert_eq!(data.len() as u64, total);
    assert!(data.iter().all(|&byte| byte == 0x5a));
    assert_eq!(
        completed_shared_hashes(&dir, total)
            .await
            .unwrap()
            .unwrap()
            .len(),
        8
    );
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn queued_ranges_fill_idle_workers_before_a_slow_range_finishes() {
    let total = 64 * 1024 * 1024;
    let mut timings = Vec::new();
    for planned in [4, 8, 8, 4] {
        let server = TestServer::new(
            total,
            if planned == 8 {
                "queued-gated"
            } else {
                "queued-skew"
            },
        );
        let (dir, _, mut probe) = parts(total, planned).await;
        probe.final_url = Some(server.url.clone());
        let ranges = split_ranges(total, planned);
        prepare_parts(&dir, &probe, &ranges).await.unwrap();
        let segments = segment_counters(&dir, &ranges).await.unwrap();
        let started = Instant::now();
        DownloadManager::download_ranges(
            &download_client_builder().no_proxy().build().unwrap(),
            &RateLimiter::new(0),
            &task(),
            &CancellationToken::new(),
            &server.url,
            &dir,
            &segments,
            &probe,
        )
        .await
        .unwrap();
        timings.push((planned, started.elapsed().as_secs_f64()));
        assert_eq!(
            server.requests.lock().unwrap().len(),
            planned,
            "All useful ranges requested exactly once"
        );
        assert!(fs::read(dir.join("0.part"))
            .await
            .unwrap()
            .iter()
            .all(|&b| b == 0x5a));
        if planned == 8 {
            let stats: serde_json::Value = download_client_builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(server.url.join("/stats").unwrap())
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let served = stats["served"].as_array().unwrap();
            let slow_done = served.iter().find(|visit| visit["start"] == 0).unwrap()["done"]
                .as_f64()
                .unwrap();
            assert!(served.iter().any(|visit| visit["start"].as_u64().unwrap() >= total / 2 && visit["at"].as_f64().unwrap() < slow_done), "Idle workers must claim later queued ranges while the first range is still receiving");
        }
        fs::remove_dir_all(dir).await.unwrap();
    }
    let baseline: f64 = timings
        .iter()
        .filter(|(n, _)| *n == 4)
        .map(|(_, s)| s)
        .sum();
    let queued: f64 = timings
        .iter()
        .filter(|(n, _)| *n == 8)
        .map(|(_, s)| s)
        .sum();
    eprintln!("Bounded queued-range experiment: {timings:?}");
    eprintln!("Baseline aggregate {baseline:.3}s, queued aggregate {queued:.3}s; speed qualification belongs in quiet full-app trials");
}

#[tokio::test]
async fn cancellation_flushes_partial_bytes_and_resume_appends_exactly() {
    let total = 2 * 1024 * 1024;
    let server = TestServer::new(total, "slow");
    let (dir, segments, probe) = parts(total, 1).await;
    let task = task();
    let client = Client::builder().no_proxy().build().unwrap();
    let limiter = RateLimiter::new(0);
    let cancel = CancellationToken::new();
    let (result, _) = tokio::join!(
        DownloadManager::download_ranges(
            &client,
            &limiter,
            &task,
            &cancel,
            &server.url,
            &dir,
            &segments,
            &probe
        ),
        async {
            tokio::time::timeout(Duration::from_secs(10), async {
                while segments[0].downloaded.load(Ordering::Relaxed) < 64 * 1024 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("The first transfer must start before cancelling");
            cancel.cancel();
        }
    );
    assert!(matches!(result, Err(EngineError::Cancelled)));
    let saved = fs::metadata(dir.join("0.part")).await.unwrap().len();
    assert!(saved > 0 && saved < total);
    assert_eq!(saved, segments[0].downloaded.load(Ordering::Relaxed));
    DownloadManager::download_ranges(
        &client,
        &limiter,
        &task,
        &CancellationToken::new(),
        &server.url,
        &dir,
        &segments,
        &probe,
    )
    .await
    .unwrap();
    verify_parts(&dir, &segments).await;
    assert_eq!(server.requests.lock().unwrap()[1].0, saved);
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn automatic_admission_waits_cancels_and_resumes_exact_parts() {
    let total = 8 * 1024 * 1024;
    let server = TestServer::new(total, "slow");
    let (dir, segments, probe) = parts(total, 4).await;
    let task = task();
    let policy = crate::performance::LivePolicy::new(1, 4, 64 * 1024);
    *task.performance.lock().unwrap() = Some(policy.clone());
    let client = Client::builder().no_proxy().build().unwrap();
    let limiter = RateLimiter::new(0);
    let token = CancellationToken::new();
    let (result, _) = tokio::join!(
        DownloadManager::download_ranges(
            &client,
            &limiter,
            &task,
            &token,
            &server.url,
            &dir,
            &segments,
            &probe
        ),
        async {
            tokio::time::timeout(Duration::from_secs(10), async {
                while segments
                    .iter()
                    .map(|s| s.downloaded.load(Ordering::Relaxed))
                    .sum::<u64>()
                    < 64 * 1024
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            assert!(
                segments
                    .iter()
                    .filter(|s| s.active.load(Ordering::Relaxed))
                    .count()
                    <= 1
            );
            assert!(segments.iter().any(|s| s.waiting.load(Ordering::Relaxed)));
            token.cancel();
        }
    );
    assert!(matches!(result, Err(EngineError::Cancelled)));
    let counters = segment_counters(&dir, &split_ranges(total, 4))
        .await
        .unwrap();
    assert!(
        counters
            .iter()
            .map(|s| s.downloaded.load(Ordering::Relaxed))
            .sum::<u64>()
            > 0
    );
    policy.disable();
    *task.performance.lock().unwrap() = None;
    DownloadManager::download_ranges(
        &client,
        &limiter,
        &task,
        &CancellationToken::new(),
        &server.url,
        &dir,
        &counters,
        &probe,
    )
    .await
    .unwrap();
    verify_parts(&dir, &counters).await;
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn transient_failures_retry_only_the_failed_range() {
    let total = 8 * 1024 * 1024;
    let client = Client::builder().no_proxy().build().unwrap();
    let limiter = RateLimiter::new(0);
    for mode in ["retry", "drop", "short"] {
        let server = TestServer::new(total, mode);
        let (dir, segments, probe) = parts(total, 4).await;
        let job = task();
        job.health.accepted();
        DownloadManager::download_ranges(
            &client,
            &limiter,
            &job,
            &CancellationToken::new(),
            &server.url,
            &dir,
            &segments,
            &probe,
        )
        .await
        .unwrap();
        // Evidence exists before any UI inspection, even with both remote grants absent.
        let report = job.health.snapshot(false);
        assert!(job.analytics_sample.lock().unwrap().is_none());
        assert!(job.quality_sample.lock().unwrap().is_none());
        assert!(report.causes.iter().any(|(cause, n)| *n > 0
            && *cause
                == if mode == "retry" {
                    crate::health::Cause::Http503
                } else {
                    crate::health::Cause::BodyIncomplete
                }));
        assert!(report.received_wire_bytes >= total);
        assert!(report
            .stages
            .iter()
            .any(|s| s.phase == crate::health::Phase::Headers));
        assert!(report
            .stages
            .iter()
            .any(|s| s.phase == crate::health::Phase::Retry));
        assert!(
            report.durable_completed_ms.is_none(),
            "Receiving all parts does not prove catalog completion"
        );
        let safe = serde_json::to_string(&report).unwrap();
        assert!(!safe.contains("127.0.0.1") && !safe.contains("file.bin"));
        verify_parts(&dir, &segments).await;
        let requests = server.requests.lock().unwrap().clone();
        for segment in segments.iter().skip(1) {
            assert_eq!(
                requests
                    .iter()
                    .filter(
                        |&&(start, end)| start == segment.range.start && end == segment.range.end
                    )
                    .count(),
                1,
                "A healthy range must keep its original connection: {mode}"
            );
        }
        assert_eq!(requests.len(), 5, "{mode}: {requests:?}");
        if matches!(mode, "drop" | "short") {
            assert!(
                requests.iter().any(|&(start, _)| start == 123_456),
                "Resume exactly after the flushed partial body."
            );
        }
        fs::remove_dir_all(dir).await.unwrap();
    }
}

#[tokio::test]
async fn changed_or_encoded_representations_are_rejected_before_writing() {
    for mode in ["changed", "compressed"] {
        let total = 1024 * 1024;
        let server = TestServer::new(total, mode);
        let (dir, segments, mut probe) = parts(total, 1).await;
        if mode == "changed" {
            probe.validator = Some("\"v1\"".into());
        }
        let result = DownloadManager::download_ranges(
            &Client::builder().no_proxy().build().unwrap(),
            &RateLimiter::new(0),
            &task(),
            &CancellationToken::new(),
            &server.url,
            &dir,
            &segments,
            &probe,
        )
        .await;
        if mode == "changed" {
            assert!(matches!(
                result,
                Err(EngineError::Observed(
                    crate::health::Cause::SourceChanged,
                    _
                ))
            ));
        } else {
            assert!(matches!(result, Err(EngineError::Message(_))));
        }
        assert!(
            !dir.join("0.part").exists(),
            "Unverified bytes must not enter the resume file"
        );
        assert_eq!(segments[0].downloaded.load(Ordering::Relaxed), 0);
        fs::remove_dir_all(dir).await.unwrap();
    }
}

#[tokio::test]
async fn redirect_credentials_are_origin_scoped_and_loops_fail_boundedly() {
    let server = TestServer::new(1024, "redirect-secret");
    let client = download_client_builder().no_proxy().build().unwrap();
    let request = client
        .get(server.url.clone())
        .header(header::COOKIE, "secret=private")
        .header(header::AUTHORIZATION, "Bearer private")
        .header(header::ORIGIN, "https://initial.test")
        .header(header::REFERER, "https://initial.test/private");
    let (response, _origin, _global) = send_admitted(
        &client,
        request,
        &CancellationToken::new(),
        None,
        #[cfg(feature = "test-tools")]
        None,
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_ne!(response.url().origin(), server.url.origin());
    assert_eq!(response.bytes().await.unwrap().len(), 1024);
    let looping = TestServer::new(1024, "redirect-loop");
    let result = send_admitted(
        &client,
        client.get(looping.url.clone()),
        &CancellationToken::new(),
        None,
        #[cfg(feature = "test-tools")]
        None,
    )
    .await;
    assert!(matches!(result, Err(EngineError::Message(_))));
}

#[tokio::test]
async fn unknown_total_never_sends_if_range_without_range() {
    let server = TestServer::new(1024, "forbid-unranged-if-range");
    let (dir, _, mut probe) = parts(1024, 1).await;
    probe.total_bytes = None;
    probe.accepts_ranges = true;
    let ranges = [ByteRange {
        start: 0,
        end: u64::MAX,
    }];
    let segments = segment_counters(&dir, &ranges).await.unwrap();
    DownloadManager::download_ranges(
        &download_client_builder().no_proxy().build().unwrap(),
        &RateLimiter::new(0),
        &task(),
        &CancellationToken::new(),
        &server.url,
        &dir,
        &segments,
        &probe,
    )
    .await
    .unwrap();
    assert_eq!(fs::read(dir.join("0.part")).await.unwrap().len(), 1024);
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn trickling_tail_resumes_only_its_flushed_suffix() {
    let total = 32 * 1024 * 1024;
    let server = TestServer::new(total, "trickle");
    let (dir, segments, mut probe) = parts(total, 4).await;
    probe.validator = Some("\"v1\"".into());
    tokio::time::timeout(
        Duration::from_secs(50),
        DownloadManager::download_ranges(
            &download_client_builder().no_proxy().build().unwrap(),
            &RateLimiter::new(0),
            &task(),
            &CancellationToken::new(),
            &server.url,
            &dir,
            &segments,
            &probe,
        ),
    )
    .await
    .expect("A trickling socket must not keep the job alive indefinitely")
    .unwrap();
    verify_parts(&dir, &segments).await;
    let requests = server.requests.lock().unwrap().clone();
    assert_eq!(
        requests.len(),
        5,
        "Keep the three healthy requests: {requests:?}"
    );
    assert!(requests
        .iter()
        .any(|&(start, end)| start > 1024 * 1024 && end == segments[0].range.end));
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn degraded_renewal_uses_the_last_attempt_without_restarting_an_improved_source() {
    for (mode, attempts) in [
        ("renewal-regresses", 3),
        ("renewal-improves", 2),
        ("renewal-steady", 3),
    ] {
        let total = 32 * 1024 * 1024;
        let server = TestServer::new(total, mode);
        let (dir, _, mut probe) = parts(total, 4).await;
        probe.final_url = Some(server.url.clone());
        let ranges = split_ranges(total, 4);
        prepare_parts(&dir, &probe, &ranges).await.unwrap();
        let segments = segment_counters(&dir, &ranges).await.unwrap();
        let client = download_client_builder().no_proxy().build().unwrap();
        tokio::time::timeout(
            Duration::from_secs(60),
            DownloadManager::download_ranges(
                &client,
                &RateLimiter::new(0),
                &task(),
                &CancellationToken::new(),
                &server.url,
                &dir,
                &segments,
                &probe,
            ),
        )
        .await
        .expect("A replacement that regresses must not trap a validated range")
        .unwrap();
        assert_eq!(
            completed_shared_hashes(&dir, total)
                .await
                .unwrap()
                .unwrap()
                .len(),
            4
        );
        let data = fs::read(dir.join("0.part")).await.unwrap();
        assert_eq!(data.len() as u64, total);
        assert!(data.iter().all(|&byte| byte == 0x5a));
        let stats: serde_json::Value = client
            .get(server.url.join("/stats").unwrap())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(stats["peak"].as_u64().unwrap() <= 4);
        let visits = server.requests.lock().unwrap().clone();
        let renewed: Vec<_> = visits
            .iter()
            .filter(|(_, end)| *end == segments[0].range.end)
            .collect();
        assert_eq!(renewed.len(), attempts, "{mode}: {visits:?}");
        assert_eq!(visits.len(), 3 + attempts);
        assert!(renewed.windows(2).all(|pair| pair[0].0 < pair[1].0));
        for (index, segment) in segments.iter().enumerate() {
            let checkpoint: PartCheckpoint = serde_json::from_slice(
                &fs::read(dir.join(format!("{index}.progress.json")))
                    .await
                    .unwrap(),
            )
            .unwrap();
            let bytes = &data[segment.range.start as usize..=segment.range.end as usize];
            assert_eq!(checkpoint.bytes, segment.range.len());
            assert_eq!(checkpoint.sha256, format!("{:x}", Sha256::digest(bytes)));
        }
        fs::remove_dir_all(dir).await.unwrap();
    }
}

#[tokio::test]
async fn final_slow_attempt_keeps_progress_and_reports_degradation_without_a_fourth_request() {
    let total = 32 * 1024 * 1024;
    let server = TestServer::new(total, "renewal-final-slow");
    let (dir, _, mut probe) = parts(total, 4).await;
    probe.final_url = Some(server.url.clone());
    let ranges = split_ranges(total, 4);
    prepare_parts(&dir, &probe, &ranges).await.unwrap();
    let segments = segment_counters(&dir, &ranges).await.unwrap();
    let job = task();
    tokio::time::timeout(
        Duration::from_secs(70),
        DownloadManager::download_ranges(
            &download_client_builder().no_proxy().build().unwrap(),
            &RateLimiter::new(0),
            &job,
            &CancellationToken::new(),
            &server.url,
            &dir,
            &segments,
            &probe,
        ),
    )
    .await
    .expect("The final progressing response must survive until the source improves")
    .unwrap();
    assert_eq!(
        job.record.read().await.extra.get("slowSourceRetained"),
        Some(&json!(true))
    );
    let visits = server.requests.lock().unwrap().clone();
    assert_eq!(
        visits
            .iter()
            .filter(|(_, end)| *end == segments[0].range.end)
            .count(),
        3
    );
    assert_eq!(visits.len(), 6, "Do not exceed the existing retry budget");
    let data = fs::read(dir.join("0.part")).await.unwrap();
    assert_eq!(data.len() as u64, total);
    assert!(data.iter().all(|&byte| byte == 0x5a));
    assert_eq!(
        completed_shared_hashes(&dir, total)
            .await
            .unwrap()
            .unwrap()
            .len(),
        4
    );
    let health = job.health.snapshot(false);
    assert!(health
        .retry_evidence
        .iter()
        .any(|evidence| evidence.attempt == 3 && evidence.after_bps.is_some()));
    assert!(health
        .retry_evidence
        .iter()
        .any(|evidence| evidence.rehashed_bytes > 0));
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn weak_transport_recovers_while_healthy_ranges_continue() {
    let total = 128 * 1024 * 1024;
    let server = TestServer::new(total, "weak");
    let (dir, segments, mut probe) = parts(total, 4).await;
    probe.validator = Some("\"fixture\"".into());
    let client = download_client_builder().no_proxy().build().unwrap();
    let limiter = RateLimiter::new(0);
    let task = task();
    let cancel = CancellationToken::new();
    let transfer = DownloadManager::download_ranges(
        &client,
        &limiter,
        &task,
        &cancel,
        &server.url,
        &dir,
        &segments,
        &probe,
    );
    let (result, _) = tokio::join!(transfer, async {
        tokio::time::timeout(Duration::from_secs(23), async {
            while !server
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|&(start, _)| start == 1024)
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("Recover the flushed prefix before the 30-second read timeout");
        assert!(segments[1..]
            .iter()
            .any(|s| s.active.load(Ordering::Relaxed)));
    });
    result.unwrap();
    verify_parts(&dir, &segments).await;
    assert_eq!(server.requests.lock().unwrap().len(), 5);
    fs::remove_dir_all(dir).await.unwrap();
}

// One range keeps failing while the others complete, or are still advancing
// (slow). Instead of failing the whole file when its attempts run out, the
// range goes back on the queue and resumes; a range that never recovers still
// fails after a bounded number of requests.
#[tokio::test]
async fn an_exhausted_range_is_requeued_while_healthy_ranges_complete() {
    let total = 4 * 1024 * 1024;
    for (mode, requests) in [
        ("flaky-range", 7),
        ("flaky-range-slow", 7),
        ("dead-range", RANGE_ATTEMPTS * (1 + MAX_REQUEUES as usize)),
    ] {
        let server = TestServer::new(total, mode);
        let (dir, segments, probe) = parts(total, 4).await;
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            DownloadManager::download_ranges(
                &download_client_builder().no_proxy().build().unwrap(),
                &RateLimiter::new(0),
                &task(),
                &CancellationToken::new(),
                &server.url,
                &dir,
                &segments,
                &probe,
            ),
        )
        .await
        .expect("A failing range must recover or fail within its bounded budget");
        if mode.starts_with("flaky-range") {
            result.unwrap();
            verify_parts(&dir, &segments).await;
        } else {
            assert!(
                matches!(result, Err(EngineError::RetryAfter { .. })),
                "{result:?}"
            );
        }
        let second = segments[1].range;
        let attempts = server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(start, _)| (second.start..=second.end).contains(start))
            .count();
        assert_eq!(attempts, requests, "{mode}");
        fs::remove_dir_all(dir).await.unwrap();
    }
}

// A connection that goes silent is replaced after BODY_STALL instead of
// waiting for the 30-second read timeout, and resumes from its saved offset.
#[tokio::test]
async fn a_silent_connection_is_replaced_before_the_read_timeout() {
    let total = 1024 * 1024;
    let server = TestServer::new(total, "weak");
    let (dir, segments, probe) = parts(total, 1).await;
    let started = Instant::now();
    DownloadManager::download_ranges(
        &download_client_builder().no_proxy().build().unwrap(),
        &RateLimiter::new(0),
        &task(),
        &CancellationToken::new(),
        &server.url,
        &dir,
        &segments,
        &probe,
    )
    .await
    .unwrap();
    verify_parts(&dir, &segments).await;
    assert!(
        started.elapsed() < Duration::from_secs(25),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        *server.requests.lock().unwrap(),
        [(0, total - 1), (1024, total - 1)]
    );
    fs::remove_dir_all(dir).await.unwrap();
}

// A single stream whose file has an identity continues an interrupted body
// with a validated range instead of starting over. A server that then ignores
// the range restarts the file on that same response.
#[tokio::test]
async fn an_interrupted_single_stream_continues_with_a_validated_range() {
    let total = 1024 * 1024;
    for (mode, validator) in [
        ("drop", "\"fixture\""),
        ("lastmod-drop", "Mon, 01 Jan 2024 00:00:00 GMT"),
        ("drop-ignore", "\"fixture\""),
    ] {
        let server = TestServer::new(total, mode);
        let (dir, segments, mut probe) = parts(total, 1).await;
        probe.accepts_ranges = false;
        probe.validator = Some(validator.into());
        DownloadManager::download_ranges(
            &download_client_builder().no_proxy().build().unwrap(),
            &RateLimiter::new(0),
            &task(),
            &CancellationToken::new(),
            &server.url,
            &dir,
            &segments,
            &probe,
        )
        .await
        .unwrap_or_else(|error| panic!("{mode}: {error}"));
        verify_parts(&dir, &segments).await;
        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2, "{mode}: {requests:?}");
        assert_eq!(requests[0], (0, total - 1), "{mode}");
        assert!(requests[1].0 > 0, "{mode}: continue from the saved offset");
        fs::remove_dir_all(dir).await.unwrap();
    }
}

#[test]
fn retry_backoff_grows_with_jitter_and_stays_capped() {
    let first = retry_backoff(0);
    assert!(first >= Duration::from_millis(500) && first < Duration::from_millis(756));
    let fourth = retry_backoff(3);
    assert!(fourth >= Duration::from_secs(4) && fourth < Duration::from_millis(4256));
    for attempt in [5, 7, 64, usize::MAX] {
        let delay = retry_backoff(attempt);
        assert!(delay >= Duration::from_secs(10) && delay < Duration::from_millis(10_256));
    }
}

#[tokio::test]
async fn shared_host_pause_does_not_renew_healthy_transports() {
    let total = 32 * 1024 * 1024;
    let server = TestServer::new(total, "host-pause");
    let (dir, segments, probe) = parts(total, 4).await;
    DownloadManager::download_ranges(
        &download_client_builder().no_proxy().build().unwrap(),
        &RateLimiter::new(0),
        &task(),
        &CancellationToken::new(),
        &server.url,
        &dir,
        &segments,
        &probe,
    )
    .await
    .unwrap();
    assert_eq!(server.requests.lock().unwrap().len(), 4);
    verify_parts(&dir, &segments).await;
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn a_fast_completed_range_does_not_restart_steady_peers() {
    let total = 128 * 1024 * 1024;
    let server = TestServer::new(total, "uneven-rates");
    let (dir, segments, mut probe) = parts(total, 4).await;
    probe.validator = Some("\"fixture\"".into());
    tokio::time::timeout(
        Duration::from_secs(90),
        DownloadManager::download_ranges(
            &download_client_builder().no_proxy().build().unwrap(),
            &RateLimiter::new(0),
            &task(),
            &CancellationToken::new(),
            &server.url,
            &dir,
            &segments,
            &probe,
        ),
    )
    .await
    .expect("Uneven but steady ranges must finish")
    .unwrap();
    verify_parts(&dir, &segments).await;
    assert_eq!(
        server.requests.lock().unwrap().len(),
        4,
        "A finished range's faster rate must not cause healthy peers to retry"
    );
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn legacy_local_ledger_is_preserved_instead_of_silently_reset() {
    let (dir, segments, probe) = parts(1024, 1).await;
    let ledger = br#"{"committed":[123],"direct_path":"old.fetchrail-part"}"#;
    fs::write(dir.join("transfer.json"), ledger).await.unwrap();
    fs::write(dir.join("0.part"), b"preserved bytes")
        .await
        .unwrap();
    let ranges = segments.iter().map(|s| s.range).collect::<Vec<_>>();
    assert!(prepare_parts(&dir, &probe, &ranges).await.is_err());
    assert_eq!(fs::read(dir.join("transfer.json")).await.unwrap(), ledger);
    assert_eq!(
        fs::read(dir.join("0.part")).await.unwrap(),
        b"preserved bytes"
    );
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn damaged_saved_state_is_not_replaced_with_empty_history() {
    let (dir, _, _) = parts(1, 1).await;
    let path = dir.join("downloads.json");
    assert!(read_saved_json::<Vec<StoredDownload>>(&path)
        .await
        .unwrap()
        .is_none());
    fs::write(&path, b"{damaged-private-state}").await.unwrap();
    let error = read_saved_json::<Vec<StoredDownload>>(&path)
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("preserved"));
    assert!(!error.contains("damaged-private-state"));
    assert_eq!(fs::read(&path).await.unwrap(), b"{damaged-private-state}");
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn shared_staging_resumes_verified_prefixes_and_repairs_only_corrupted_ranges() {
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};
    let total = 32 * 1024 * 1024;
    let server = TestServer::new(total, "validated-slow");
    let (dir, _, mut probe) = parts(total, 4).await;
    probe.validator = Some("\"v1\"".into());
    let ranges = split_ranges(total, 4);
    prepare_parts(&dir, &probe, &ranges).await.unwrap();
    assert!(shared_staging(&dir).await.unwrap());
    let segments = segment_counters(&dir, &ranges).await.unwrap();
    let cancel = CancellationToken::new();
    let client = download_client_builder().no_proxy().build().unwrap();
    let download_task = task();
    let limiter = RateLimiter::new(0);
    let (result, _) = tokio::join!(
        DownloadManager::download_ranges(
            &client,
            &limiter,
            &download_task,
            &cancel,
            &server.url,
            &dir,
            &segments,
            &probe,
        ),
        async {
            tokio::time::timeout(Duration::from_secs(10), async {
                while segments
                    .iter()
                    .any(|segment| segment.downloaded.load(Ordering::Relaxed) < 64 * 1024)
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("Each staging writer must receive bytes before cancellation");
            cancel.cancel();
        }
    );
    assert!(matches!(result, Err(EngineError::Cancelled)));
    let mut saved = Vec::new();
    for (index, range) in ranges.iter().enumerate() {
        let checkpoint = part_checkpoint(&dir, index, range.len())
            .await
            .unwrap()
            .unwrap();
        assert!(checkpoint.bytes > 0 && checkpoint.bytes < range.len());
        saved.push(checkpoint.bytes);
    }
    assert_eq!(fs::metadata(dir.join("0.part")).await.unwrap().len(), total);
    assert!(
        !dir.join("1.part").exists(),
        "Parallel ranges share one private file"
    );
    let mut damaged = fs::OpenOptions::new()
        .write(true)
        .open(dir.join("0.part"))
        .await
        .unwrap();
    damaged.seek(std::io::SeekFrom::Start(0)).await.unwrap();
    damaged.write_all(b"corrupt").await.unwrap();
    damaged.sync_all().await.unwrap();
    drop(damaged);
    prepare_parts(&dir, &probe, &ranges).await.unwrap();
    let resumed = segment_counters(&dir, &ranges).await.unwrap();
    DownloadManager::download_ranges(
        &client,
        &limiter,
        &download_task,
        &CancellationToken::new(),
        &server.url,
        &dir,
        &resumed,
        &probe,
    )
    .await
    .unwrap();
    assert!(fs::read(dir.join("0.part"))
        .await
        .unwrap()
        .iter()
        .all(|&byte| byte == 0x5a));
    let requests = server.requests.lock().unwrap().clone();
    assert_eq!(requests.iter().filter(|&&(start, _)| start == 0).count(), 2);
    for index in 1..4 {
        assert!(
            requests
                .iter()
                .any(|&(start, end)| start == ranges[index].start + saved[index]
                    && end == ranges[index].end),
            "Healthy ranges resume their exact durable suffix"
        );
    }
    let output = dir.join("published.bin");
    let checksum = format!("{:x}", Sha256::digest(vec![0x5a; total as usize]));
    join_parts_cancellable(
        &dir,
        &output,
        &split_ranges(total, 1),
        total,
        &AtomicU64::new(0),
        Some(&checksum),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(fs::metadata(&output).await.unwrap().len(), total);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            fs::metadata(dir.join("0.part")).await.unwrap().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(dir.join("0.progress.json"))
                .await
                .unwrap()
                .mode()
                & 0o777,
            0o600
        );
    }
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn old_large_part_files_keep_their_layout_and_resume_offsets() {
    let total = 8 * 1024 * 1024;
    let server = TestServer::new(total, "validated-slow");
    let (dir, _, mut probe) = parts(total, 4).await;
    probe.validator = Some("\"v1\"".into());
    let ranges = split_ranges(total, 4);
    let legacy = serde_json::json!({"total_bytes": total, "ranges": ranges,
        "validator": "\"v1\"", "accepts_ranges": true});
    let legacy_bytes = serde_json::to_vec(&legacy).unwrap();
    fs::write(dir.join("transfer.json"), &legacy_bytes)
        .await
        .unwrap();
    fs::write(dir.join("0.part"), vec![0x5a; 123_456])
        .await
        .unwrap();
    prepare_parts(&dir, &probe, &ranges).await.unwrap();
    assert_ne!(
        fs::read(dir.join("transfer.json")).await.unwrap(),
        legacy_bytes,
        "Legacy checkpoints have no URL identity, so they must not be reused"
    );
    assert!(shared_staging(&dir).await.unwrap());
    let segments = segment_counters(&dir, &ranges).await.unwrap();
    DownloadManager::download_ranges(
        &download_client_builder().no_proxy().build().unwrap(),
        &RateLimiter::new(0),
        &task(),
        &CancellationToken::new(),
        &server.url,
        &dir,
        &segments,
        &probe,
    )
    .await
    .unwrap();
    assert_eq!(fs::metadata(dir.join("0.part")).await.unwrap().len(), total);
    assert!(!server
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|&(start, _)| start == 123_456));
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn single_stream_retries_restart_and_unknown_lengths_complete() {
    let total = 512 * 1024;
    let client = Client::builder().no_proxy().build().unwrap();
    let limiter = RateLimiter::new(0);
    // A validated, interrupted single stream continues instead; see
    // an_interrupted_single_stream_continues_with_a_validated_range.
    for (mode, ranges, validated) in [
        ("retry", false, true),
        ("unknown", false, true),
        ("drop", true, false),
    ] {
        eprintln!("Single-stream fixture: {mode}, ranges={ranges}, validated={validated}");
        let server = TestServer::new(total, mode);
        let (dir, mut segments, mut probe) = parts(total, 1).await;
        probe.accepts_ranges = ranges;
        if !validated {
            probe.validator = None;
        }
        if mode == "unknown" {
            probe.total_bytes = None;
            segments = segment_counters(
                &dir,
                &[ByteRange {
                    start: 0,
                    end: u64::MAX,
                }],
            )
            .await
            .unwrap();
        }
        tokio::time::timeout(
            Duration::from_secs(15),
            DownloadManager::download_ranges(
                &client,
                &limiter,
                &task(),
                &CancellationToken::new(),
                &server.url,
                &dir,
                &segments,
                &probe,
            ),
        )
        .await
        .expect("A small single-stream fixture must finish or report failure")
        .unwrap();
        let bytes = fs::read(dir.join("0.part")).await.unwrap();
        assert_eq!(bytes.len() as u64, total);
        assert!(bytes.iter().all(|&byte| byte == 0x5a));
        assert_eq!(segments[0].downloaded.load(Ordering::Relaxed), total);
        assert!(server
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|&(start, _)| start == 0));
        fs::remove_dir_all(dir).await.unwrap();
    }
}

#[tokio::test]
async fn ignored_and_invalid_ranges_stop_all_connections() {
    let total = 2 * 1024 * 1024;
    let client = Client::builder().no_proxy().build().unwrap();
    let limiter = RateLimiter::new(0);
    for mode in ["ignore", "invalid"] {
        let server = TestServer::new(total, mode);
        let (dir, segments, probe) = parts(total, 4).await;
        let result = DownloadManager::download_ranges(
            &client,
            &limiter,
            &task(),
            &CancellationToken::new(),
            &server.url,
            &dir,
            &segments,
            &probe,
        )
        .await;
        if mode == "ignore" {
            assert!(matches!(result, Err(EngineError::RangeUnsupported)));
        } else {
            assert!(matches!(
                result,
                Err(EngineError::Observed(crate::health::Cause::RangeInvalid, _))
            ));
        }
        assert!(segments
            .iter()
            .all(|segment| !segment.active.load(Ordering::Relaxed)));
        assert!(segments
            .iter()
            .all(|segment| segment.downloaded.load(Ordering::Relaxed) == 0));
        fs::remove_dir_all(dir).await.unwrap();
    }
}

#[cfg(feature = "test-tools")]
#[tokio::test]
async fn transport_only_diagnostics_cannot_complete_or_record_durable_bytes() {
    let total = 1024 * 1024;
    let server = TestServer::new(total, "normal");
    let client = Client::builder().no_proxy().build().unwrap();
    for cancelled in [false, true] {
        let response = client
            .get(server.url.clone())
            .header(RANGE, format!("bytes=0-{}", total - 1))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        let trace = trace::Trace::default();
        let cancel = CancellationToken::new();
        if cancelled {
            cancel.cancel();
        }
        let result =
            DownloadManager::receive_transport_only(response, total, &trace, &cancel).await;
        if cancelled {
            assert!(matches!(result, Err(EngineError::Cancelled)));
        } else {
            assert!(
                matches!(result, Err(EngineError::Message(message)) if message.contains("cannot publish"))
            );
        }
        let snapshot = trace.snapshot();
        assert_eq!(snapshot["networkBytes"], if cancelled { 0 } else { total });
        assert_eq!(snapshot["durableBytes"], 0);
        assert_eq!(snapshot["catalogAcknowledged"], false);
        assert_eq!(snapshot["transportOnly"], true);
    }
}

#[tokio::test]
async fn buffered_connections_still_share_live_speed_limits() {
    let total = 512 * 1024;
    let server = TestServer::new(total, "normal");
    let (dir, segments, probe) = parts(total, 4).await;
    let task = task();
    task.limiter.set_limit(256 * 1024);
    let limiter = RateLimiter::new(128 * 1024);
    let client = Client::builder().no_proxy().build().unwrap();
    let started = Instant::now();
    DownloadManager::download_ranges(
        &client,
        &limiter,
        &task,
        &CancellationToken::new(),
        &server.url,
        &dir,
        &segments,
        &probe,
    )
    .await
    .unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(3600),
        "All four connections must share the global 128 KiB/s limit."
    );
    verify_parts(&dir, &segments).await;
    fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "512 MiB disk/network throughput benchmark; run with npm run engine:bench"]
async fn transfer_throughput() {
    let total = std::env::var("FETCHRAIL_BENCH_BYTES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(512 * 1024 * 1024);
    let expected = std::env::var("FETCHRAIL_BENCH_SHA256")
        .expect("The fixture must provide the final SHA-256.");
    let url = Url::parse(
        &std::env::var("FETCHRAIL_BENCH_URL")
            .expect("Run npm run engine:bench to start the benchmark server."),
    )
    .unwrap();
    let client = download_client_builder().no_proxy().build().unwrap();
    let limiter = RateLimiter::new(0);
    let connections =
        std::env::var("FETCHRAIL_BENCH_CONNECTIONS").unwrap_or_else(|_| "1,4,8".into());
    for connections in connections
        .split(',')
        .map(|count| count.parse::<usize>().unwrap())
    {
        for run in 0..=5 {
            let (dir, segments, probe) = parts(total, connections).await;
            let job = task();
            job.record.write().await.connections = connections;
            let started = Instant::now();
            DownloadManager::download_ranges(
                &client,
                &limiter,
                &job,
                &CancellationToken::new(),
                &url,
                &dir,
                &segments,
                &probe,
            )
            .await
            .unwrap();
            let network_seconds = started.elapsed().as_secs_f64();
            let joined = dir.join("complete.bin");
            let ranges = segments.iter().map(|s| s.range).collect::<Vec<_>>();
            join_parts(&dir, &joined, &ranges, total, &AtomicU64::new(0), None).unwrap();
            let seconds = started.elapsed().as_secs_f64();
            verify_file_hash(&joined, &expected, &CancellationToken::new()).unwrap();
            eprintln!(
                "BENCHMARK {}",
                serde_json::json!({"connections":connections,"run":run,"warmup":run==0,"bytes":total,"seconds":seconds,"networkSeconds":network_seconds,"finalizationSeconds":seconds-network_seconds,"mbps":total as f64/seconds/1_000_000.0,"sha256":expected})
            );
            for (index, segment) in segments.iter().enumerate() {
                assert_eq!(
                    fs::metadata(dir.join(format!("{index}.part")))
                        .await
                        .unwrap()
                        .len(),
                    segment.range.len()
                );
            }
            fs::remove_dir_all(dir).await.unwrap();
        }
    }
}
