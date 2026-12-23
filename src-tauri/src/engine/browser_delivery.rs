use std::{
    collections::{BTreeMap, VecDeque},
    io::Write as _,
    path::{Component, Path, PathBuf},
    sync::{atomic::Ordering, Arc, Mutex},
};

use base64::Engine as _;
use chrono::Utc;
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};
use tokio::fs;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use crate::{
    model::{DownloadRecord, DownloadStatus},
    native_protocol::{BrowserDeliveryPhase, BrowserSource, NativeParams},
};

use super::{
    require_committed_handoff, safe_file_name, unique_destination, DownloadManager, DownloadTask,
};

const MAX_DISMISSED_DELIVERIES: usize = 512;
const STREAM_WRITER_CAPACITY: usize = 512 * 1024;

type StreamWriter = Arc<Mutex<std::io::BufWriter<std::fs::File>>>;

struct RunningGuard(Arc<DownloadTask>);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::Release);
    }
}

pub(crate) fn is_browser_delivery(record: &DownloadRecord) -> bool {
    record
        .extra
        .get("browserDelivery")
        .and_then(|v| v.as_bool())
        == Some(true)
}

pub(crate) fn browser_delivery_handoff_key(record: &DownloadRecord) -> Option<&str> {
    record
        .extra
        .get("handoffId")
        .and_then(|v| v.as_str())
        .map(|raw| raw.split(':').next().unwrap_or(raw))
}

fn sanitize_delivery_url(raw: Option<&str>) -> String {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty());
    match trimmed {
        Some(url) if url.starts_with("data:") && url.len() > 256 => {
            let prefix = url
                .split(',')
                .next()
                .and_then(|head| head.split(';').next())
                .filter(|p| p.len() <= 64)
                .unwrap_or("data:application/octet-stream");
            format!("{prefix};browser-generated")
        }
        Some(url) => url.to_owned(),
        None => "browser://download".into(),
    }
}

fn infer_file_name(params: &NativeParams) -> String {
    if let Some(name) = params
        .suggested_file_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return safe_file_name(name);
    }
    if let Some(source) = params
        .source_path
        .as_deref()
        .and_then(|p| Path::new(p).file_name())
        .and_then(|n| n.to_str())
        .filter(|s| !s.trim().is_empty())
    {
        return safe_file_name(source);
    }
    if let Some(raw_url) = params.url.as_deref() {
        if let Ok(parsed) = Url::parse(raw_url) {
            if matches!(parsed.scheme(), "http" | "https") {
                return safe_file_name(&super::name_from_url(&parsed));
            }
            if let Some(last) = parsed
                .path_segments()
                .and_then(|mut segs| segs.next_back())
                .filter(|s| !s.trim().is_empty())
            {
                return safe_file_name(last);
            }
        }
    }
    "download.bin".into()
}

pub(crate) async fn validate_browser_source_path(path: &Path) -> Result<u64, String> {
    if !path.is_absolute() {
        return Err("Browser download path must be absolute.".into());
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err("Browser download path must not contain parent traversals.".into());
    }
    for component in path.components() {
        let part = component.as_os_str().to_string_lossy().to_ascii_lowercase();
        if matches!(part.as_str(), ".ssh" | ".gnupg" | ".aws") {
            return Err("Browser download source path is not permitted.".into());
        }
    }
    let normalized = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let forbidden_prefixes = [
        "/etc/",
        "/usr/",
        "/bin/",
        "/sbin/",
        "/system/",
        "/library/",
        "/private/etc/",
        "/var/root/",
    ];
    if forbidden_prefixes
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
    {
        return Err("Browser download source path is in a protected directory.".into());
    }
    // Windows system directories (e.g. c:/windows, c:/program files, c:/programdata)
    if let Some(after_drive) = normalized
        .strip_prefix(|c: char| c.is_ascii_alphabetic())
        .and_then(|s| s.strip_prefix(":/"))
    {
        for prefix in [
            "windows/",
            "windows",
            "program files/",
            "program files (x86)/",
            "programdata/",
        ] {
            if after_drive == prefix.trim_end_matches('/') || after_drive.starts_with(prefix) {
                return Err("Browser download source path is in a protected directory.".into());
            }
        }
    }
    let metadata = fs::symlink_metadata(path)
        .await
        .map_err(|error| format!("Could not read browser file {}: {error}", path.display()))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err("Browser download source path cannot be a reparse point.".into());
        }
    }
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("Browser download source path must be a regular file.".into());
    }
    Ok(metadata.len())
}

fn spawn_browser_delivery_completion(app: AppHandle, record: DownloadRecord) {
    if app.try_state::<Arc<DownloadManager>>().is_some() {
        tauri::async_runtime::spawn(async move {
            crate::download_window::on_completion(&app, &record).await;
        });
    }
}

pub(crate) async fn browser_stream_staging_path(handoff_key: &str) -> Result<PathBuf, String> {
    let parsed = Uuid::parse_str(handoff_key.trim())
        .map_err(|_| "Invalid browser stream identifier.".to_string())?;
    let data_dir = crate::platform::app_data_dir()?;
    Ok(data_dir
        .join("browser-streams")
        .join(format!("{}.part", parsed.hyphenated())))
}

pub(crate) async fn cleanup_browser_stream_file(handoff_key: &str) {
    if let Ok(path) = browser_stream_staging_path(handoff_key).await {
        let _ = fs::remove_file(path).await;
    }
}

async fn resolve_delivery_destination(
    directory: &Path,
    file_name: &str,
    source_path: Option<&str>,
) -> PathBuf {
    let candidate = directory.join(file_name);
    let same_in_place = source_path.is_some_and(|src| {
        matches!(
            (std::fs::canonicalize(src), std::fs::canonicalize(&candidate)),
            (Ok(a), Ok(b)) if a == b
        )
    });
    if same_in_place {
        candidate
    } else {
        unique_destination(directory, file_name).await
    }
}

async fn publish_browser_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    let source = source.to_owned();
    let destination = destination.to_owned();
    tokio::task::spawn_blocking(move || crate::platform::publish_noreplace(&source, &destination))
        .await
        .map_err(std::io::Error::other)?
}

pub(crate) async fn adopt_browser_file(
    source: &Path,
    dest_dir: &Path,
    file_name: &str,
    source_url: &str,
    windows_attachment_check: bool,
) -> Result<(PathBuf, u64), String> {
    let size = validate_browser_source_path(source).await?;
    fs::create_dir_all(dest_dir)
        .await
        .map_err(|error| format!("Could not create destination directory: {error}"))?;
    let clean_name = safe_file_name(file_name);
    let candidate = dest_dir.join(&clean_name);
    if let (Ok(src_canon), Ok(dst_canon)) = (
        std::fs::canonicalize(source),
        std::fs::canonicalize(&candidate),
    ) {
        if src_canon == dst_canon {
            return Ok((candidate, size));
        }
    }
    let target = unique_destination(dest_dir, &clean_name).await;
    if publish_browser_file(source, &target).await.is_ok() {
        #[cfg(windows)]
        {
            let _ = crate::platform::mark_download(
                &target,
                source_url,
                &clean_name,
                windows_attachment_check,
                &CancellationToken::new(),
                None,
                #[cfg(feature = "test-tools")]
                None,
            )
            .await;
        }
        #[cfg(not(windows))]
        let _ = (source_url, windows_attachment_check);
        return Ok((target, size));
    }

    // Cross-volume or locked rename fallback: blocking 4 MiB sequential copy, sync, rename, then remove source.
    let temp = dest_dir.join(format!(".fetchrail-adopt-{}.part", Uuid::new_v4()));
    let copy_result = async {
        let source_copy = source.to_owned();
        let temp_copy = temp.clone();
        let copied = tokio::task::spawn_blocking(move || -> Result<u64, String> {
            use std::io::{Read, Write};
            let mut open_src = std::fs::OpenOptions::new();
            open_src.read(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                open_src
                    .custom_flags(windows::Win32::Storage::FileSystem::FILE_FLAG_SEQUENTIAL_SCAN.0);
            }
            let mut src = open_src
                .open(&source_copy)
                .map_err(|error| format!("Could not open browser file: {error}"))?;
            let mut dst = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_copy)
                .map_err(|error| format!("Could not create destination file: {error}"))?;
            let mut buffer = vec![0u8; 4 * 1024 * 1024];
            let mut copied = 0u64;
            loop {
                let read = match src.read(&mut buffer) {
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Ok(n) => n,
                    Err(error) => return Err(format!("Could not read browser file: {error}")),
                };
                if read == 0 {
                    break;
                }
                dst.write_all(&buffer[..read])
                    .map_err(|error| format!("Could not write destination file: {error}"))?;
                copied += read as u64;
            }
            dst.sync_all()
                .map_err(|error| format!("Could not sync destination file: {error}"))?;
            Ok(copied)
        })
        .await
        .map_err(|error| format!("Could not finish copying browser file: {error}"))??;
        if copied != size {
            return Err("Copied browser file size did not match source file.".into());
        }
        #[cfg(windows)]
        {
            let _ = crate::platform::mark_download(
                &temp,
                source_url,
                &clean_name,
                windows_attachment_check,
                &CancellationToken::new(),
                None,
                #[cfg(feature = "test-tools")]
                None,
            )
            .await;
        }
        publish_browser_file(&temp, &target)
            .await
            .map_err(|error| format!("Could not finalize adopted file: {error}"))?;
        Ok(())
    }
    .await;

    if let Err(error) = copy_result {
        let _ = fs::remove_file(&temp).await;
        return Err(error);
    }
    let _ = fs::remove_file(source).await;
    Ok((target, size))
}

fn delivery_status_payload(record: &DownloadRecord) -> Value {
    let confirmed = record
        .extra
        .get("browserDeliveryConfirmed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let control = record
        .extra
        .get("browserDeliveryControl")
        .and_then(|v| v.as_str())
        .unwrap_or("continue");
    let adopted = record.status == DownloadStatus::Completed
        && record
            .extra
            .get("browserDeliveryState")
            .and_then(|v| v.as_str())
            == Some("completed");
    json!({
        "id": record.id,
        "status": record.status,
        "control": control,
        "adopted": adopted,
        "confirmed": confirmed
    })
}

pub(crate) fn record_dismissed_delivery(
    dismissed: &std::sync::Mutex<VecDeque<String>>,
    handoff_key: &str,
) {
    let mut guard = dismissed.lock().expect("dismissed deliveries poisoned");
    if guard.iter().any(|entry| entry == handoff_key) {
        return;
    }
    if guard.len() >= MAX_DISMISSED_DELIVERIES {
        guard.pop_front();
    }
    guard.push_back(handoff_key.to_owned());
}

fn is_dismissed_delivery(
    dismissed: &std::sync::Mutex<VecDeque<String>>,
    handoff_key: &str,
) -> bool {
    dismissed
        .lock()
        .expect("dismissed deliveries poisoned")
        .iter()
        .any(|entry| entry == handoff_key)
}

impl DownloadManager {
    pub(crate) fn close_browser_stream(&self, key: &str) {
        let writer = self
            .browser_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
        drop(writer);
    }

    pub(crate) async fn finalize_browser_delivery(
        self: &Arc<Self>,
        id: Uuid,
    ) -> Result<DownloadRecord, String> {
        let task = self.task(id).await?;
        if task
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("Browser file adoption is already in progress.".into());
        }
        let _guard = RunningGuard(task.clone());
        let (source_path, dest_dir, file_name, source_url, windows_attachment_check) = {
            let settings = self.settings.read().await.clone();
            let record = task.record.read().await;
            if !is_browser_delivery(&record) {
                return Err("Not a browser-delivered download.".into());
            }
            if record.status == DownloadStatus::Completed {
                return Ok(record.clone());
            }
            if task.cancelled.load(Ordering::Acquire) || record.status == DownloadStatus::Cancelled
            {
                return Err("Browser download was cancelled before adoption.".into());
            }
            let source_path = record
                .extra
                .get("browserDeliverySourcePath")
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
                .ok_or_else(|| "Browser download has not finished writing yet.".to_string())?;
            let dest_path = PathBuf::from(&record.destination);
            let dest_dir = dest_path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from(&settings.default_download_dir));
            (
                source_path,
                dest_dir,
                record.file_name.clone(),
                record.url.clone(),
                settings.windows_attachment_check,
            )
        };
        self.check_torrent_path(&dest_dir.join(&file_name)).await?;
        let expected = task.record.read().await.total_bytes;
        let actual = validate_browser_source_path(&source_path).await?;
        if expected.is_some_and(|size| size != actual) {
            return Err("Browser file size changed before adoption.".into());
        }
        let (final_path, final_size) = adopt_browser_file(
            &source_path,
            &dest_dir,
            &file_name,
            &source_url,
            windows_attachment_check,
        )
        .await?;

        let _persist = self.persist_lock.lock().await;
        let snapshot = {
            let mut record = task.record.write().await;
            if task.cancelled.load(Ordering::Acquire) || record.status == DownloadStatus::Cancelled
            {
                return Err("Browser download was cancelled during adoption.".into());
            }
            record.destination = final_path.to_string_lossy().to_string();
            record.file_name = final_path
                .file_name()
                .and_then(|v| v.to_str())
                .unwrap_or(&file_name)
                .to_owned();
            record.total_bytes = Some(final_size);
            record.downloaded_bytes = final_size;
            record.merged_bytes = final_size;
            record.speed_bps = 0;
            record.eta_seconds = None;
            record.status = DownloadStatus::Completed;
            record.error = None;
            record.finished_at = Some(Utc::now());
            record.extra.remove("browserDeliverySourcePath");
            record.extra.remove("handoffActivationPending");
            record.extra.remove("handoffDisposition");
            record
                .extra
                .insert("browserDeliveryState".into(), json!("completed"));
            record
                .extra
                .insert("browserDeliveryConfirmed".into(), json!(true));
            record
                .extra
                .insert("browserDeliveryControl".into(), json!("continue"));
            record.clone()
        };
        self.persist_records_locked()
            .await
            .map_err(|error| error.to_string())?;
        self.emit_record(&snapshot);
        spawn_browser_delivery_completion(self.app.clone(), snapshot.clone());
        Ok(snapshot)
    }

    async fn create_browser_delivery_task(
        self: &Arc<Self>,
        app: &AppHandle,
        key: &str,
        params: &NativeParams,
        is_stream: bool,
    ) -> Result<(DownloadRecord, Option<u64>), String> {
        let settings = self.settings.read().await.clone();
        let requested_queue = params
            .queue
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("Default")
            .to_owned();
        let queue = self
            .canonical_queue_name(&requested_queue)
            .await
            .ok_or_else(|| format!("Queue '{requested_queue}' does not exist."))?;
        let file_name = infer_file_name(params);
        let directory = params
            .directory
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| settings.folder_for(&file_name));
        self.check_torrent_path(&directory.join(&file_name)).await?;
        fs::create_dir_all(&directory)
            .await
            .map_err(|error| format!("Could not create destination directory: {error}"))?;
        let source_path_for_dest = if is_stream {
            None
        } else {
            params.source_path.as_deref()
        };
        let destination =
            resolve_delivery_destination(&directory, &file_name, source_path_for_dest).await;
        self.check_torrent_path(&destination).await?;

        let auto_start = params.auto_start.unwrap_or(false);
        let has_source = !is_stream && params.source_path.is_some();
        let source_size = if !is_stream {
            if let Some(source_path) = params.source_path.as_deref() {
                Some(validate_browser_source_path(Path::new(source_path)).await?)
            } else {
                None
            }
        } else {
            None
        };
        let id = Uuid::new_v4();
        let mut extra = BTreeMap::from([
            ("handoffId".into(), json!(format!("{key}:0"))),
            ("handoffCommitted".into(), json!(true)),
            ("handoffQualified".into(), json!(true)),
            ("browserDelivery".into(), json!(true)),
            ("browserDeliveryConfirmed".into(), json!(auto_start)),
            ("browserDeliveryControl".into(), json!("continue")),
            (
                "browserDeliveryState".into(),
                json!(if has_source { "ready" } else { "downloading" }),
            ),
        ]);
        if is_stream {
            extra.insert("browserDeliveryStream".into(), json!(true));
            extra.insert("browserDeliveryStreamSeq".into(), json!(0u64));
        }
        if let Some(reason) = &params.reason {
            extra.insert("browserDeliveryReason".into(), json!(reason));
        }
        if !is_stream {
            if let Some(source_path) = &params.source_path {
                extra.insert("browserDeliverySourcePath".into(), json!(source_path));
            }
        }
        if !auto_start {
            extra.insert("handoffDisposition".into(), json!("confirm"));
        }
        let record = DownloadRecord {
            torrent: None,
            id,
            extra,
            expected_sha256: None,
            url: sanitize_delivery_url(params.url.as_deref()),
            file_name: destination
                .file_name()
                .and_then(|v| v.to_str())
                .unwrap_or(&file_name)
                .to_owned(),
            destination: destination.to_string_lossy().to_string(),
            status: if auto_start {
                DownloadStatus::Downloading
            } else {
                DownloadStatus::Paused
            },
            total_bytes: source_size.or(params.total_bytes.filter(|&n| n > 0)),
            downloaded_bytes: source_size.unwrap_or_else(|| params.downloaded_bytes.unwrap_or(0)),
            merged_bytes: 0,
            speed_bps: params.speed_bps.unwrap_or(0),
            eta_seconds: None,
            connections: 1,
            requested_connections: Some(1),
            connections_manual: false,
            error: if auto_start {
                None
            } else {
                Some(if is_stream {
                    "Browser capture ready. Review the file and choose Resume to start.".into()
                } else {
                    "Received via browser. Confirm where to save this file.".into()
                })
            },
            created_at: Utc::now(),
            finished_at: None,
            queue,
            scheduled_for: None,
            segments: Vec::new(),
            name_locked: false,
            speed_limit_bps: 0,
            resume_supported: Some(false),
            completion_options: Default::default(),
            progress_requested: auto_start
                && !matches!(params.source, Some(BrowserSource::BrowserBatch)),
        };
        let task = Arc::new(DownloadTask::new(record.clone(), None, None, None));
        task.paused.store(!auto_start, Ordering::Release);
        self.tasks.write().await.insert(id, task);
        self.persist_records()
            .await
            .map_err(|error| error.to_string())?;
        self.emit_record(&record);
        if !auto_start {
            crate::prompt_for_download(app, id);
        }
        Ok((record, source_size))
    }

    pub(crate) async fn sync_browser_download(
        self: &Arc<Self>,
        app: &AppHandle,
        params: NativeParams,
    ) -> Result<Value, String> {
        self.reject_diagnostics()?;
        let key = params
            .handoff_id
            .as_deref()
            .ok_or("Handoff id is required.")?
            .to_owned();
        let phase = params.phase.ok_or("Browser delivery phase is required.")?;
        let existing = self.get_handoff(&key).await.into_iter().next();

        if existing.is_none() && is_dismissed_delivery(&self.dismissed_browser_deliveries, &key) {
            return Ok(json!({
                "status": "cancelled",
                "control": "cancel",
                "adopted": false,
                "confirmed": false
            }));
        }

        match phase {
            BrowserDeliveryPhase::Start => {
                if let Some(record) = existing {
                    return Ok(delivery_status_payload(&record));
                }
                let auto_start = params.auto_start.unwrap_or(false);
                let (record, source_size) = self
                    .create_browser_delivery_task(app, &key, &params, false)
                    .await?;
                if auto_start && source_size.is_some() {
                    let completed = self.finalize_browser_delivery(record.id).await?;
                    return Ok(delivery_status_payload(&completed));
                }
                Ok(delivery_status_payload(&record))
            }
            BrowserDeliveryPhase::StreamBegin => {
                if let Some(record) = existing {
                    return Ok(delivery_status_payload(&record));
                }
                let staging_path = browser_stream_staging_path(&key).await?;
                let writer = tokio::task::spawn_blocking({
                    let staging_path = staging_path.clone();
                    move || -> Result<StreamWriter, String> {
                        if let Some(parent) = staging_path.parent() {
                            std::fs::create_dir_all(parent).map_err(|error| {
                                format!("Could not prepare browser stream folder: {error}")
                            })?;
                        }
                        let file = std::fs::OpenOptions::new()
                            .write(true)
                            .create(true)
                            .truncate(true)
                            .open(&staging_path)
                            .map_err(|error| {
                                format!("Could not initialize browser stream file: {error}")
                            })?;
                        Ok(Arc::new(Mutex::new(std::io::BufWriter::with_capacity(
                            STREAM_WRITER_CAPACITY,
                            file,
                        ))))
                    }
                })
                .await
                .map_err(|error| format!("Could not initialize browser stream file: {error}"))??;
                self.browser_streams
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key.clone(), writer);
                let (record, _) = match self
                    .create_browser_delivery_task(app, &key, &params, true)
                    .await
                {
                    Ok(created) => created,
                    Err(error) => {
                        self.close_browser_stream(&key);
                        let _ = fs::remove_file(&staging_path).await;
                        return Err(error);
                    }
                };
                Ok(delivery_status_payload(&record))
            }
            BrowserDeliveryPhase::StreamChunk => {
                let Some(record) = existing else {
                    return Ok(json!({
                        "status": "cancelled",
                        "control": "cancel",
                        "adopted": false,
                        "confirmed": false
                    }));
                };
                if matches!(
                    record.status,
                    DownloadStatus::Completed | DownloadStatus::Cancelled
                ) {
                    return Ok(delivery_status_payload(&record));
                }
                if record
                    .extra
                    .get("browserDeliveryStream")
                    .and_then(|v| v.as_bool())
                    != Some(true)
                {
                    return Err("Download is not accepting browser stream chunks.".into());
                }
                let seq = params
                    .chunk_seq
                    .ok_or("Browser stream chunk requires a sequence number.")?;
                let expected = record
                    .extra
                    .get("browserDeliveryStreamSeq")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if seq < expected {
                    return Ok(delivery_status_payload(&record));
                }
                if seq != expected {
                    return Err("Out-of-order browser stream chunk.".into());
                }
                let encoded = params
                    .chunk_base64
                    .as_deref()
                    .ok_or("Missing browser stream chunk payload.")?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .map_err(|_| "Invalid base64 browser stream chunk.".to_string())?;
                let byte_len = bytes.len() as u64;
                let cached = self
                    .browser_streams
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&key)
                    .cloned();
                let writer = if let Some(writer) = cached {
                    writer
                } else {
                    let staging_path = browser_stream_staging_path(&key).await?;
                    let opened =
                        tokio::task::spawn_blocking(move || -> Result<StreamWriter, String> {
                            let file = std::fs::OpenOptions::new()
                                .write(true)
                                .append(true)
                                .open(&staging_path)
                                .map_err(|error| {
                                    format!("Could not append browser stream chunk: {error}")
                                })?;
                            Ok(Arc::new(Mutex::new(std::io::BufWriter::with_capacity(
                                STREAM_WRITER_CAPACITY,
                                file,
                            ))))
                        })
                        .await
                        .map_err(|error| {
                            format!("Could not append browser stream chunk: {error}")
                        })??;
                    self.browser_streams
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .entry(key.clone())
                        .or_insert_with(|| opened.clone())
                        .clone()
                };
                tokio::task::spawn_blocking(move || -> Result<(), String> {
                    let mut guard = writer.lock().unwrap_or_else(|e| e.into_inner());
                    guard
                        .write_all(&bytes)
                        .map_err(|error| format!("Could not write browser stream chunk: {error}"))
                })
                .await
                .map_err(|error| format!("Could not write browser stream chunk: {error}"))??;
                let task = self.task(record.id).await?;
                let snapshot = {
                    let mut saved = task.record.write().await;
                    if matches!(
                        saved.status,
                        DownloadStatus::Completed | DownloadStatus::Cancelled
                    ) {
                        return Ok(delivery_status_payload(&saved));
                    }
                    saved.downloaded_bytes = saved.downloaded_bytes.saturating_add(byte_len);
                    if let Some(total) = params.total_bytes.filter(|&n| n > 0) {
                        saved.total_bytes = Some(total);
                    }
                    if let Some(speed) = params.speed_bps {
                        saved.speed_bps = speed;
                        saved.eta_seconds = saved.total_bytes.and_then(|total| {
                            (speed > 0 && total > saved.downloaded_bytes)
                                .then(|| (total - saved.downloaded_bytes) / speed)
                        });
                    }
                    saved.extra.insert(
                        "browserDeliveryStreamSeq".into(),
                        json!(seq.saturating_add(1)),
                    );
                    saved.clone()
                };
                self.emit_progress(&snapshot);
                Ok(delivery_status_payload(&snapshot))
            }
            BrowserDeliveryPhase::StreamFinish => {
                let Some(record) = existing else {
                    self.close_browser_stream(&key);
                    cleanup_browser_stream_file(&key).await;
                    return Ok(json!({
                        "status": "cancelled",
                        "control": "cancel",
                        "adopted": false,
                        "confirmed": false
                    }));
                };
                if record.status == DownloadStatus::Cancelled {
                    self.close_browser_stream(&key);
                    cleanup_browser_stream_file(&key).await;
                    return Ok(delivery_status_payload(&record));
                }
                if record.status == DownloadStatus::Completed {
                    self.close_browser_stream(&key);
                    return Ok(delivery_status_payload(&record));
                }
                let writer = self
                    .browser_streams
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key);
                if let Some(writer) = writer {
                    tokio::task::spawn_blocking(move || -> Result<(), String> {
                        let mut guard = writer.lock().unwrap_or_else(|e| e.into_inner());
                        guard
                            .flush()
                            .and_then(|()| guard.get_ref().sync_all())
                            .map_err(|error| {
                                format!("Could not flush browser stream file: {error}")
                            })
                    })
                    .await
                    .map_err(|error| format!("Could not flush browser stream file: {error}"))??;
                }
                let staging_path = browser_stream_staging_path(&key).await?;
                let size = validate_browser_source_path(&staging_path).await?;
                if record.total_bytes.is_some_and(|expected| expected != size) {
                    return Err("Browser stream size did not match the announced length.".into());
                }
                let source_path = staging_path.to_string_lossy().to_string();
                let task = self.task(record.id).await?;
                let confirmed = {
                    let mut saved = task.record.write().await;
                    saved
                        .extra
                        .insert("browserDeliverySourcePath".into(), json!(source_path));
                    saved
                        .extra
                        .insert("browserDeliveryState".into(), json!("ready"));
                    saved.total_bytes = Some(size);
                    saved.downloaded_bytes = size;
                    saved.speed_bps = 0;
                    saved.eta_seconds = None;
                    saved
                        .extra
                        .get("browserDeliveryConfirmed")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                };
                if confirmed {
                    let completed = self.finalize_browser_delivery(record.id).await?;
                    Ok(delivery_status_payload(&completed))
                } else {
                    self.persist_records()
                        .await
                        .map_err(|error| error.to_string())?;
                    let snapshot = task.record.read().await.clone();
                    self.emit_record(&snapshot);
                    Ok(delivery_status_payload(&snapshot))
                }
            }
            BrowserDeliveryPhase::StreamAbort => {
                self.close_browser_stream(&key);
                cleanup_browser_stream_file(&key).await;
                let Some(record) = existing else {
                    return Ok(json!({
                        "status": "cancelled",
                        "control": "cancel",
                        "adopted": false,
                        "confirmed": false
                    }));
                };
                if matches!(
                    record.status,
                    DownloadStatus::Completed | DownloadStatus::Cancelled
                ) {
                    return Ok(delivery_status_payload(&record));
                }
                let err_text = params
                    .error
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("The browser stream stopped before finishing.");
                let is_user_cancel = err_text.eq_ignore_ascii_case("USER_CANCELED")
                    || err_text.eq_ignore_ascii_case("ABORTED");
                let task = self.task(record.id).await?;
                let snapshot = {
                    let mut saved = task.record.write().await;
                    saved.status = if is_user_cancel {
                        DownloadStatus::Cancelled
                    } else {
                        DownloadStatus::Failed
                    };
                    saved.error = Some(if is_user_cancel {
                        "Cancelled in browser.".into()
                    } else {
                        format!("Browser capture failed: {err_text}")
                    });
                    saved
                        .extra
                        .insert("browserDeliveryState".into(), json!("failed"));
                    saved
                        .extra
                        .insert("browserDeliveryControl".into(), json!("cancel"));
                    saved.extra.remove("browserDeliverySourcePath");
                    saved.speed_bps = 0;
                    saved.eta_seconds = None;
                    saved.finished_at = Some(Utc::now());
                    saved.clone()
                };
                self.persist_records()
                    .await
                    .map_err(|error| error.to_string())?;
                self.emit_record(&snapshot);
                Ok(delivery_status_payload(&snapshot))
            }
            BrowserDeliveryPhase::Progress => {
                let Some(record) = existing else {
                    return Err("Browser delivery record was not found.".into());
                };
                let task = self.task(record.id).await?;
                if !is_browser_delivery(&record) {
                    return Err("Download is not browser-delivered.".into());
                }
                let settings = self.settings.read().await.clone();
                let snapshot = {
                    let mut saved = task.record.write().await;
                    if matches!(
                        saved.status,
                        DownloadStatus::Completed | DownloadStatus::Cancelled
                    ) {
                        return Ok(delivery_status_payload(&saved));
                    }
                    if let Some(downloaded) = params.downloaded_bytes {
                        saved.downloaded_bytes = downloaded;
                    }
                    if let Some(total) = params.total_bytes.filter(|&n| n > 0) {
                        saved.total_bytes = Some(total);
                    }
                    if let Some(speed) = params.speed_bps {
                        saved.speed_bps = speed;
                        saved.eta_seconds = saved.total_bytes.and_then(|total| {
                            (speed > 0 && total > saved.downloaded_bytes)
                                .then(|| (total - saved.downloaded_bytes) / speed)
                        });
                    }
                    let confirmed = saved
                        .extra
                        .get("browserDeliveryConfirmed")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if !confirmed && !saved.name_locked {
                        if let Some(suggested) = params
                            .suggested_file_name
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            let clean = safe_file_name(suggested);
                            if clean != saved.file_name {
                                let current_parent = Path::new(&saved.destination)
                                    .parent()
                                    .map(Path::to_path_buf);
                                let old_default = settings.folder_for(&saved.file_name);
                                let target_dir = if current_parent.as_ref() == Some(&old_default) {
                                    let sorted = settings.folder_for(&clean);
                                    if fs::create_dir_all(&sorted).await.is_ok() {
                                        sorted
                                    } else {
                                        old_default
                                    }
                                } else {
                                    current_parent.unwrap_or_else(|| settings.folder_for(&clean))
                                };
                                let dest = unique_destination(&target_dir, &clean).await;
                                saved.file_name = dest
                                    .file_name()
                                    .and_then(|v| v.to_str())
                                    .unwrap_or(&clean)
                                    .to_owned();
                                saved.destination = dest.to_string_lossy().to_string();
                            }
                        }
                    }
                    if saved
                        .extra
                        .get("browserDeliveryControl")
                        .and_then(|v| v.as_str())
                        == Some("resume")
                    {
                        saved
                            .extra
                            .insert("browserDeliveryControl".into(), json!("continue"));
                        saved.status = DownloadStatus::Downloading;
                    }
                    saved.clone()
                };
                self.emit_record(&snapshot);
                Ok(delivery_status_payload(&snapshot))
            }
            BrowserDeliveryPhase::Complete => {
                let Some(record) = existing else {
                    return Err("Browser delivery record was not found.".into());
                };
                let task = self.task(record.id).await?;
                if !is_browser_delivery(&record) {
                    return Err("Download is not browser-delivered.".into());
                }
                if record.status == DownloadStatus::Completed {
                    return Ok(delivery_status_payload(&record));
                }
                if record.status == DownloadStatus::Cancelled {
                    return Ok(delivery_status_payload(&record));
                }
                let source_path = params
                    .source_path
                    .as_deref()
                    .ok_or("Browser delivery completion requires a source path.")?;
                let file_size = validate_browser_source_path(Path::new(source_path)).await?;
                let confirmed = {
                    let mut saved = task.record.write().await;
                    saved
                        .extra
                        .insert("browserDeliverySourcePath".into(), json!(source_path));
                    saved
                        .extra
                        .insert("browserDeliveryState".into(), json!("ready"));
                    saved
                        .extra
                        .insert("browserDeliveryControl".into(), json!("continue"));
                    saved.total_bytes = Some(file_size);
                    saved.downloaded_bytes = file_size;
                    saved.speed_bps = 0;
                    saved.eta_seconds = None;
                    saved
                        .extra
                        .get("browserDeliveryConfirmed")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                };
                if confirmed {
                    let completed = self.finalize_browser_delivery(record.id).await?;
                    Ok(delivery_status_payload(&completed))
                } else {
                    self.persist_records()
                        .await
                        .map_err(|error| error.to_string())?;
                    let snapshot = task.record.read().await.clone();
                    self.emit_record(&snapshot);
                    Ok(delivery_status_payload(&snapshot))
                }
            }
            BrowserDeliveryPhase::Failed => {
                let Some(record) = existing else {
                    return Ok(json!({
                        "status": "cancelled",
                        "control": "cancel",
                        "adopted": false,
                        "confirmed": false
                    }));
                };
                let task = self.task(record.id).await?;
                if matches!(
                    record.status,
                    DownloadStatus::Completed | DownloadStatus::Cancelled
                ) {
                    return Ok(delivery_status_payload(&record));
                }
                let err_text = params
                    .error
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("The browser download did not finish.");
                let is_user_cancel = err_text.eq_ignore_ascii_case("USER_CANCELED");
                let snapshot = {
                    let mut saved = task.record.write().await;
                    saved.status = if is_user_cancel {
                        DownloadStatus::Cancelled
                    } else {
                        DownloadStatus::Failed
                    };
                    saved.error = Some(if is_user_cancel {
                        "Cancelled in browser.".into()
                    } else {
                        format!("Browser download failed: {err_text}")
                    });
                    saved
                        .extra
                        .insert("browserDeliveryState".into(), json!("failed"));
                    saved
                        .extra
                        .insert("browserDeliveryControl".into(), json!("continue"));
                    saved.extra.remove("browserDeliverySourcePath");
                    saved.speed_bps = 0;
                    saved.eta_seconds = None;
                    saved.finished_at = Some(Utc::now());
                    saved.clone()
                };
                self.persist_records()
                    .await
                    .map_err(|error| error.to_string())?;
                self.emit_record(&snapshot);
                Ok(delivery_status_payload(&snapshot))
            }
            BrowserDeliveryPhase::Status => {
                let Some(record) = existing else {
                    return Ok(json!({
                        "status": "cancelled",
                        "control": "cancel",
                        "adopted": false,
                        "confirmed": false
                    }));
                };
                Ok(delivery_status_payload(&record))
            }
        }
    }

    pub(crate) async fn resume_browser_delivery(
        self: &Arc<Self>,
        id: Uuid,
    ) -> Result<DownloadRecord, String> {
        let task = self.task(id).await?;
        let state = {
            let mut record = task.record.write().await;
            require_committed_handoff(&record)?;
            if record.status == DownloadStatus::Completed {
                return Ok(record.clone());
            }
            record
                .extra
                .insert("browserDeliveryConfirmed".into(), json!(true));
            record.extra.remove("handoffActivationPending");
            record.extra.remove("handoffDisposition");
            record
                .extra
                .get("browserDeliveryState")
                .and_then(|v| v.as_str())
                .unwrap_or("failed")
                .to_owned()
        };
        if state == "ready" {
            return self.finalize_browser_delivery(id).await;
        }
        if state == "downloading" {
            let _persist = self.persist_lock.lock().await;
            let snapshot = {
                let mut record = task.record.write().await;
                let was_paused = record.status == DownloadStatus::Paused;
                record.status = DownloadStatus::Downloading;
                record.error = None;
                record.extra.insert(
                    "browserDeliveryControl".into(),
                    json!(if was_paused { "resume" } else { "continue" }),
                );
                task.paused.store(false, Ordering::Release);
                task.cancelled.store(false, Ordering::Release);
                record.clone()
            };
            self.persist_records_locked()
                .await
                .map_err(|error| error.to_string())?;
            self.emit_record(&snapshot);
            return Ok(snapshot);
        }
        Err("This browser download is no longer active. Restart it in your browser.".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn validate_browser_source_path_rejects_relative_traversal_sensitive_and_symlinks() {
        assert!(validate_browser_source_path(Path::new("relative/file.zip"))
            .await
            .is_err());
        let root = std::env::temp_dir().join(format!("fetchrail-bd-sec-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).await.unwrap();
        let file = root.join("ok.bin");
        fs::write(&file, b"hello").await.unwrap();
        assert_eq!(validate_browser_source_path(&file).await.unwrap(), 5);

        let traversal = root.join("sub").join("..").join("ok.bin");
        assert!(validate_browser_source_path(&traversal).await.is_err());

        let ssh = root.join(".ssh");
        fs::create_dir_all(&ssh).await.unwrap();
        let key = ssh.join("id_rsa");
        fs::write(&key, b"secret").await.unwrap();
        assert!(validate_browser_source_path(&key).await.is_err());

        assert!(
            validate_browser_source_path(&root).await.is_err(),
            "directories rejected"
        );
        #[cfg(windows)]
        assert!(
            validate_browser_source_path(Path::new("C:\\Windows\\System32\\cmd.exe"))
                .await
                .is_err()
        );
        #[cfg(not(windows))]
        assert!(validate_browser_source_path(Path::new("/etc/passwd"))
            .await
            .is_err());
        let _ = fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn adopt_browser_file_moves_renames_dedups_and_handles_same_path_in_place() {
        let root = std::env::temp_dir().join(format!("fetchrail-bd-adopt-{}", Uuid::new_v4()));
        let browser_dir = root.join("browser");
        let dest_dir = root.join("dest");
        fs::create_dir_all(&browser_dir).await.unwrap();
        fs::create_dir_all(&dest_dir).await.unwrap();

        let src1 = browser_dir.join("raw-download");
        fs::write(&src1, b"wetransfer-zip-bytes").await.unwrap();
        let (final1, size1) = adopt_browser_file(
            &src1,
            &dest_dir,
            "kit.zip",
            "https://wetransfer.com/download/local-bartender",
            false,
        )
        .await
        .unwrap();
        assert_eq!(final1, dest_dir.join("kit.zip"));
        assert_eq!(size1, 20);
        assert_eq!(fs::read(&final1).await.unwrap(), b"wetransfer-zip-bytes");
        assert!(!src1.exists(), "source file moved to Fetchrail destination");

        // Same-name collision uses unique_destination instead of overwriting.
        let src2 = browser_dir.join("raw-download-2");
        fs::write(&src2, b"second-copy").await.unwrap();
        let (final2, size2) = adopt_browser_file(
            &src2,
            &dest_dir,
            "kit.zip",
            "blob:https://app.test/123",
            false,
        )
        .await
        .unwrap();
        assert_ne!(final2, final1);
        assert_eq!(size2, 11);
        assert_eq!(fs::read(&final1).await.unwrap(), b"wetransfer-zip-bytes");
        assert_eq!(fs::read(&final2).await.unwrap(), b"second-copy");

        // Same-path adoption keeps file in place without duplicating it.
        let (final3, size3) = adopt_browser_file(
            &final1,
            &dest_dir,
            "kit.zip",
            "https://wetransfer.com/download/local-bartender",
            false,
        )
        .await
        .unwrap();
        assert_eq!(final3, final1);
        assert_eq!(size3, 20);
        assert_eq!(fs::read(&final1).await.unwrap(), b"wetransfer-zip-bytes");

        let _ = fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn start_with_matching_directory_and_source_path_adopts_in_place_without_renaming() {
        let root = std::env::temp_dir().join(format!("fetchrail-bd-inplace-{}", Uuid::new_v4()));
        let picked_dir = root.join("Picked");
        fs::create_dir_all(&picked_dir).await.unwrap();
        let src = picked_dir.join("kit.zip");
        fs::write(&src, b"save-as-bytes").await.unwrap();
        let src_str = src.to_string_lossy().to_string();
        let chosen = resolve_delivery_destination(&picked_dir, "kit.zip", Some(&src_str)).await;
        assert_eq!(chosen, picked_dir.join("kit.zip"));
        // Different source path with existing file at target still deduplicates.
        let other = root.join("other.zip");
        fs::write(&other, b"other-bytes").await.unwrap();
        let other_str = other.to_string_lossy().to_string();
        let deduped = resolve_delivery_destination(&picked_dir, "kit.zip", Some(&other_str)).await;
        assert_ne!(deduped, picked_dir.join("kit.zip"));
        let (final_path, size) = adopt_browser_file(
            &src,
            &picked_dir,
            "kit.zip",
            "https://wetransfer.com/download/local-bartender",
            false,
        )
        .await
        .unwrap();
        assert_eq!(final_path, chosen);
        assert_eq!(size, 13);
        let _ = fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn browser_stream_staging_path_rejects_non_uuid_and_moves_staged_file() {
        assert!(browser_stream_staging_path("../escape").await.is_err());
        assert!(browser_stream_staging_path("not-a-uuid").await.is_err());
        let id = Uuid::new_v4().to_string();
        let staged = browser_stream_staging_path(&id).await.unwrap();
        assert_eq!(staged.extension().and_then(|e| e.to_str()), Some("part"));
        if let Some(parent) = staged.parent() {
            fs::create_dir_all(parent).await.unwrap();
        }
        fs::write(&staged, b"streamed-sw-bytes").await.unwrap();
        let root = std::env::temp_dir().join(format!("fetchrail-bd-stream-{}", Uuid::new_v4()));
        let dest = root.join("out");
        let (final_path, size) = adopt_browser_file(
            &staged,
            &dest,
            "pack.zip",
            "https://wetransfer.com/download/local-bartender",
            false,
        )
        .await
        .unwrap();
        assert_eq!(size, 17);
        assert_eq!(fs::read(&final_path).await.unwrap(), b"streamed-sw-bytes");
        assert!(!staged.exists(), "staged .part file removed after adoption");
        cleanup_browser_stream_file(&id).await;
        let _ = fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn buffered_stream_writer_flushes_syncs_and_releases_handle() {
        let root = std::env::temp_dir().join(format!("fetchrail-bd-buf-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).await.unwrap();
        let staged = root.join("stream.part");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&staged)
            .unwrap();
        let writer: StreamWriter = Arc::new(Mutex::new(std::io::BufWriter::with_capacity(
            STREAM_WRITER_CAPACITY,
            file,
        )));
        let mut expected = Vec::new();
        for seq in 0u8..6 {
            let chunk = vec![seq.wrapping_add(1); 100_000];
            expected.extend_from_slice(&chunk);
            let w = writer.clone();
            tokio::task::spawn_blocking(move || {
                w.lock().unwrap().write_all(&chunk).unwrap();
            })
            .await
            .unwrap();
        }
        let w = writer;
        tokio::task::spawn_blocking(move || {
            let mut guard = w.lock().unwrap();
            guard.flush().unwrap();
            guard.get_ref().sync_all().unwrap();
        })
        .await
        .unwrap();
        assert_eq!(fs::read(&staged).await.unwrap(), expected);
        fs::remove_file(&staged).await.unwrap();
        let _ = fs::remove_dir_all(&root).await;
    }
}
