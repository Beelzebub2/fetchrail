use crate::model::BrowserRequestContext;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;
use uuid::Uuid;

pub const NATIVE_PROTOCOL_VERSION: u8 = 1;
pub const MAX_NATIVE_REQUEST_BYTES: usize = 512 * 1024;
pub const MAX_NATIVE_RESPONSE_BYTES: usize = 256 * 1024;
pub const MAX_BROWSER_ITEMS: usize = 1000;
pub const MAX_BROWSER_URL_BYTES: usize = 8192;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeRequest {
    pub v: u8,
    pub id: String,
    pub method: NativeMethod,
    #[serde(default)]
    pub params: NativeParams,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum NativeMethod {
    Ping,
    AddDownloads,
    AddTorrents,
    GetHandoff,
    CommitHandoff,
    AbortHandoff,
    GetDownloads,
    TakeBrowserRequest,
    FinishBrowserRequest,
    ControlDownload,
    ShowApp,
    ReservePrompt,
    SyncBrowserDownload,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum BrowserDeliveryPhase {
    Start,
    Progress,
    Complete,
    Failed,
    Status,
    StreamBegin,
    StreamChunk,
    StreamFinish,
    StreamAbort,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeParams {
    pub completed: Option<bool>,
    pub consumer_id: Option<Uuid>,
    pub batch_id: Option<Uuid>,
    pub directory: Option<String>,
    pub expected_sha256: Option<String>,
    pub handoff_id: Option<String>,
    pub handoff_protocol: Option<u8>,
    pub auto_start: Option<bool>,
    pub source: Option<BrowserSource>,
    #[serde(default)]
    pub items: Vec<BrowserDownloadItem>,
    pub connections: Option<usize>,
    pub queue: Option<String>,
    pub start_paused: Option<bool>,
    pub scheduled_for: Option<DateTime<Utc>>,
    pub download_id: Option<Uuid>,
    pub action: Option<DownloadAction>,
    pub speed_limit_bps: Option<u64>,
    pub phase: Option<BrowserDeliveryPhase>,
    pub url: Option<String>,
    pub suggested_file_name: Option<String>,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: Option<u64>,
    pub speed_bps: Option<u64>,
    pub mime: Option<String>,
    pub reason: Option<String>,
    pub source_path: Option<String>,
    pub chunk_base64: Option<String>,
    pub chunk_seq: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DownloadAction {
    Pause,
    Resume,
    Cancel,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BrowserSource {
    ContextMenu,
    DownloadAll,
    ClickMonitor,
    Popup,
    BrowserBatch,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrowserDownloadItem {
    pub request_headers: Option<std::collections::BTreeMap<String, String>>,
    pub expected_sha256: Option<String>,
    pub url: String,
    pub suggested_file_name: Option<String>,
    pub expected_bytes: Option<u64>,
    pub expected_mime: Option<String>,
    pub expected_etag: Option<String>,
    pub request_context: Option<BrowserRequestContext>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrowserBridgeConfig {
    pub port: u16,
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrowserBridgeEnvelope {
    pub token: String,
    pub request: NativeRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeResponse {
    pub v: u8,
    pub id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<NativeError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeError {
    pub code: String,
    pub message: String,
}

impl NativeResponse {
    pub fn success(id: impl Into<String>, result: Value) -> Self {
        Self {
            v: NATIVE_PROTOCOL_VERSION,
            id: id.into(),
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn failure(
        id: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            v: NATIVE_PROTOCOL_VERSION,
            id: id.into(),
            ok: false,
            result: None,
            error: Some(NativeError {
                code: code.into(),
                message: message.into(),
            }),
        }
    }
}

pub fn validate_request(request: &NativeRequest) -> Result<(), String> {
    if serde_json::to_vec(request).map_or(true, |bytes| bytes.len() > MAX_NATIVE_REQUEST_BYTES) {
        return Err("Native request exceeds the encoded byte limit.".into());
    }
    if request.v != NATIVE_PROTOCOL_VERSION {
        return Err("Unsupported native messaging protocol version.".into());
    }
    Uuid::parse_str(&request.id).map_err(|_| "Request id must be a UUID.".to_string())?;
    match request.method {
        NativeMethod::GetHandoff | NativeMethod::CommitHandoff | NativeMethod::AbortHandoff => {
            Uuid::parse_str(
                request
                    .params
                    .handoff_id
                    .as_deref()
                    .ok_or("Handoff id is required.")?,
            )
            .map_err(|_| "Handoff id must be a UUID.")?;
        }
        NativeMethod::TakeBrowserRequest | NativeMethod::FinishBrowserRequest => {
            if request.params.download_id.is_none() {
                return Err("Browser request id is required.".into());
            }
            if request.params.consumer_id.is_none() {
                return Err("Browser claim consumer id is required.".into());
            }
            if matches!(request.method, NativeMethod::FinishBrowserRequest)
                && (request.params.completed.is_none() || request.params.batch_id.is_none())
            {
                return Err("Browser request completion status is required.".into());
            }
        }
        NativeMethod::Ping | NativeMethod::GetDownloads | NativeMethod::ShowApp => {}
        NativeMethod::ReservePrompt => {
            Uuid::parse_str(
                request
                    .params
                    .handoff_id
                    .as_deref()
                    .ok_or("Handoff id is required.")?,
            )
            .map_err(|_| "Handoff id must be a UUID.")?;
            let [item] = request.params.items.as_slice() else {
                return Err("A prompt reservation names one download.".into());
            };
            // Only the site matters: no credentials travel with the question.
            if item.request_headers.is_some() || item.request_context.is_some() {
                return Err("A prompt reservation carries no session data.".into());
            }
            if item.url.len() > MAX_BROWSER_URL_BYTES
                || !Url::parse(&item.url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
            {
                return Err("Invalid download URL.".into());
            }
        }
        NativeMethod::AddDownloads | NativeMethod::AddTorrents => {
            if request.params.source.is_none() {
                return Err("Download requests must include their browser source.".into());
            }
            if request.params.items.is_empty() {
                return Err("Download requests must contain at least one item.".into());
            }
            if request.params.items.len() > MAX_BROWSER_ITEMS {
                return Err(format!(
                    "A browser request can contain at most {MAX_BROWSER_ITEMS} items."
                ));
            }
            if request
                .params
                .connections
                .is_some_and(|count| !(1..=32).contains(&count))
            {
                return Err("Connections must be between 1 and 32.".into());
            }
            if request.params.queue.as_ref().is_some_and(|queue| {
                queue.trim().is_empty()
                    || queue.chars().count() > 48
                    || queue.chars().any(char::is_control)
            }) {
                return Err("Invalid queue name.".into());
            }
            for item in &request.params.items {
                if item.expected_sha256.as_ref().is_some_and(|hash| {
                    hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                }) {
                    return Err("Invalid item SHA-256.".into());
                }
                if item
                    .expected_etag
                    .as_ref()
                    .is_some_and(|value| value.len() > 1024 || value.chars().any(char::is_control))
                {
                    return Err("Invalid browser entity tag.".into());
                }
                if let Some(headers) = &item.request_headers {
                    if !matches!(
                        request.params.source,
                        Some(BrowserSource::ClickMonitor | BrowserSource::BrowserBatch)
                    ) || request.method != NativeMethod::AddDownloads
                    {
                        return Err("Session headers require a captured HTTP download.".into());
                    }
                    if headers.len() > 5
                        || headers.iter().any(|(name, value)| {
                            !["cookie", "authorization", "referer", "user-agent", "origin"]
                                .contains(&name.to_ascii_lowercase().as_str())
                                || value.len() > 16384
                                || value.chars().any(char::is_control)
                        })
                    {
                        return Err("Unsupported or invalid browser session header.".into());
                    }
                }
                if let Some(context) = &item.request_context {
                    if !matches!(
                        request.params.source,
                        Some(BrowserSource::ClickMonitor | BrowserSource::BrowserBatch)
                    ) {
                        return Err(
                            "Session headers are only accepted for a captured browser download."
                                .into(),
                        );
                    }
                    for value in [
                        &context.cookie,
                        &context.authorization,
                        &context.referer,
                        &context.user_agent,
                        &context.origin,
                    ]
                    .into_iter()
                    .flatten()
                    {
                        if value.len() > 16 * 1024 || value.chars().any(char::is_control) {
                            return Err("Invalid browser request header.".into());
                        }
                    }
                }
                if item
                    .expected_mime
                    .as_ref()
                    .is_some_and(|mime| mime.len() > 255 || mime.chars().any(char::is_control))
                {
                    return Err("Invalid browser content type.".into());
                }
                if item.url.len() > MAX_BROWSER_URL_BYTES {
                    return Err("A download URL is too long.".into());
                }
                let parsed =
                    Url::parse(&item.url).map_err(|_| "Invalid download URL.".to_string())?;
                if request.method == NativeMethod::AddTorrents {
                    if parsed.scheme() != "magnet"
                        && !(matches!(parsed.scheme(), "http" | "https")
                            && (parsed.path().to_lowercase().ends_with(".torrent")
                                || item.expected_mime.as_deref().is_some_and(|mime| {
                                    mime.to_ascii_lowercase().contains("bittorrent")
                                })
                                || item.suggested_file_name.as_deref().is_some_and(|name| {
                                    name.to_ascii_lowercase().ends_with(".torrent")
                                })))
                    {
                        return Err(
                            "Torrent handoff requires a magnet or an HTTP(S) .torrent URL.".into(),
                        );
                    }
                } else if !matches!(parsed.scheme(), "http" | "https") {
                    return Err("Only HTTP and HTTPS browser downloads are accepted.".into());
                }
                if item
                    .suggested_file_name
                    .as_ref()
                    .is_some_and(|name| name.len() > 255)
                {
                    return Err("Suggested file names can be at most 255 bytes.".into());
                }
            }
        }
        NativeMethod::ControlDownload => {
            if request.params.download_id.is_none() || request.params.action.is_none() {
                return Err("Download controls require a download id and an action.".into());
            }
        }
        NativeMethod::SyncBrowserDownload => {
            Uuid::parse_str(
                request
                    .params
                    .handoff_id
                    .as_deref()
                    .ok_or("Handoff id is required.")?,
            )
            .map_err(|_| "Handoff id must be a UUID.")?;
            let phase = request
                .params
                .phase
                .ok_or("Browser delivery phase is required.")?;
            if !request.params.items.is_empty() {
                return Err("Browser delivery updates must not include session items.".into());
            }
            if let Some(url) = &request.params.url {
                if url.len() > MAX_BROWSER_URL_BYTES || url.chars().any(char::is_control) {
                    return Err("Invalid browser delivery URL.".into());
                }
                let parsed =
                    Url::parse(url).map_err(|_| "Invalid browser delivery URL.".to_string())?;
                if !matches!(
                    parsed.scheme(),
                    "http" | "https" | "blob" | "data" | "filesystem" | "browser"
                ) {
                    return Err("Unsupported browser delivery URL scheme.".into());
                }
            }
            if request
                .params
                .suggested_file_name
                .as_ref()
                .is_some_and(|name| name.len() > 255 || name.chars().any(char::is_control))
            {
                return Err("Suggested file names can be at most 255 bytes.".into());
            }
            if request
                .params
                .mime
                .as_ref()
                .is_some_and(|mime| mime.len() > 255 || mime.chars().any(char::is_control))
            {
                return Err("Invalid browser content type.".into());
            }
            if request.params.reason.as_ref().is_some_and(|reason| {
                reason.is_empty()
                    || reason.len() > 40
                    || !reason
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            }) {
                return Err("Invalid browser delivery reason.".into());
            }
            if request.params.source_path.as_ref().is_some_and(|path| {
                path.is_empty() || path.len() > 4096 || path.chars().any(char::is_control)
            }) {
                return Err("Invalid browser delivery source path.".into());
            }
            if request
                .params
                .error
                .as_ref()
                .is_some_and(|err| err.len() > 500 || err.chars().any(char::is_control))
            {
                return Err("Invalid browser delivery error message.".into());
            }
            if request.params.queue.as_ref().is_some_and(|queue| {
                queue.trim().is_empty()
                    || queue.chars().count() > 48
                    || queue.chars().any(char::is_control)
            }) {
                return Err("Invalid queue name.".into());
            }
            if matches!(
                phase,
                BrowserDeliveryPhase::Start | BrowserDeliveryPhase::StreamBegin
            ) {
                if !matches!(
                    request.params.source,
                    Some(BrowserSource::ClickMonitor | BrowserSource::BrowserBatch)
                ) {
                    return Err("Browser delivery start requires a captured browser source.".into());
                }
                if request.params.url.is_none() && request.params.suggested_file_name.is_none() {
                    return Err("Browser delivery start requires a URL or filename.".into());
                }
            }
            if phase == BrowserDeliveryPhase::Complete && request.params.source_path.is_none() {
                return Err("Browser delivery completion requires a source path.".into());
            }
            if phase == BrowserDeliveryPhase::StreamChunk {
                if request.params.chunk_seq.is_none() {
                    return Err("Browser stream chunk requires a sequence number.".into());
                }
                match request.params.chunk_base64.as_deref() {
                    Some(chunk)
                        if !chunk.is_empty()
                            && chunk.len() <= 360_000
                            && !chunk.chars().any(char::is_control) => {}
                    _ => return Err("Invalid browser stream chunk payload.".into()),
                }
            } else if request.params.chunk_base64.is_some() || request.params.chunk_seq.is_some() {
                return Err("Stream chunk data is only accepted during streamChunk.".into());
            }
        }
    }
    if (request.params.phase.is_some()
        || request.params.url.is_some()
        || request.params.suggested_file_name.is_some()
        || request.params.total_bytes.is_some()
        || request.params.downloaded_bytes.is_some()
        || request.params.speed_bps.is_some()
        || request.params.mime.is_some()
        || request.params.reason.is_some()
        || request.params.source_path.is_some()
        || request.params.chunk_base64.is_some()
        || request.params.chunk_seq.is_some()
        || request.params.error.is_some())
        && request.method != NativeMethod::SyncBrowserDownload
    {
        return Err("Browser delivery fields are only accepted by syncBrowserDownload.".into());
    }
    if !matches!(
        request.method,
        NativeMethod::AddDownloads | NativeMethod::AddTorrents | NativeMethod::SyncBrowserDownload
    ) && ((!request.params.items.is_empty() && request.method != NativeMethod::ReservePrompt)
        || (request.params.source.is_some() && request.method != NativeMethod::CommitHandoff)
        || request.params.connections.is_some()
        || request.params.queue.is_some()
        || request.params.start_paused.is_some()
        || request.params.scheduled_for.is_some()
        || request.params.speed_limit_bps.is_some())
    {
        return Err("Download options are only accepted by addDownloads.".into());
    }
    if !matches!(
        request.method,
        NativeMethod::ControlDownload
            | NativeMethod::TakeBrowserRequest
            | NativeMethod::FinishBrowserRequest
    ) && request.params.download_id.is_some()
    {
        return Err("Download ids require a download or browser request control.".into());
    }
    if request.params.action.is_some() && request.method != NativeMethod::ControlDownload {
        return Err("Download actions are only accepted by controlDownload.".into());
    }
    if request.params.completed.is_some() && request.method != NativeMethod::FinishBrowserRequest {
        return Err("Completion status is only accepted by finishBrowserRequest.".into());
    }
    if (request.params.consumer_id.is_some() || request.params.batch_id.is_some())
        && !matches!(
            request.method,
            NativeMethod::TakeBrowserRequest | NativeMethod::FinishBrowserRequest
        )
    {
        return Err("Browser claim identifiers require a browser request control.".into());
    }
    if request.params.directory.is_some() || request.params.expected_sha256.is_some() {
        if !matches!(
            request.method,
            NativeMethod::AddDownloads
                | NativeMethod::AddTorrents
                | NativeMethod::SyncBrowserDownload
        ) {
            return Err("File options are only accepted by addDownloads.".into());
        }
        if request
            .params
            .directory
            .as_ref()
            .is_some_and(|path| path.len() > 32767 || path.chars().any(char::is_control))
        {
            return Err("Invalid download directory.".into());
        }
        if request.params.expected_sha256.as_ref().is_some_and(|hash| {
            hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
            return Err("Expected SHA-256 must have 64 hexadecimal characters.".into());
        }
    }
    if request.params.handoff_protocol.is_some()
        && (request.params.handoff_protocol != Some(2)
            || !matches!(
                request.method,
                NativeMethod::AddDownloads | NativeMethod::AddTorrents
            ))
    {
        return Err("Unsupported handoff protocol.".into());
    }
    if request.params.handoff_id.is_some()
        && !matches!(
            request.method,
            NativeMethod::GetHandoff
                | NativeMethod::CommitHandoff
                | NativeMethod::AbortHandoff
                | NativeMethod::ReservePrompt
                | NativeMethod::SyncBrowserDownload
        )
    {
        return Err("Handoff id is only accepted by handoff controls.".into());
    }
    if request.params.auto_start.is_some()
        && !matches!(
            request.method,
            NativeMethod::CommitHandoff | NativeMethod::SyncBrowserDownload
        )
    {
        return Err("Auto-start is only accepted by commitHandoff.".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_request_controls_and_preserved_options_are_scoped() {
        let mut req = request("https://example.com/file.zip");
        req.params.directory = Some("C:/Chosen folder".into());
        req.params.expected_sha256 = Some("a".repeat(64));
        assert!(validate_request(&req).is_ok());
        req.params.expected_sha256 = Some("not-a-hash".into());
        assert!(validate_request(&req).is_err());
        req.params = NativeParams {
            download_id: Some(Uuid::new_v4()),
            consumer_id: Some(Uuid::new_v4()),
            ..Default::default()
        };
        req.method = NativeMethod::TakeBrowserRequest;
        assert!(validate_request(&req).is_ok());
        let consumer = req.params.consumer_id.take();
        assert!(validate_request(&req).is_err());
        req.params.consumer_id = consumer;
        req.method = NativeMethod::FinishBrowserRequest;
        assert!(validate_request(&req).is_err());
        req.params.completed = Some(false);
        req.params.batch_id = Some(Uuid::new_v4());
        assert!(validate_request(&req).is_ok());
        req.method = NativeMethod::GetDownloads;
        assert!(validate_request(&req).is_err());
    }

    #[test]
    fn installed_companion_handoff_is_accepted_without_relaxing_header_validation() {
        let mut req = request("https://example.com/file.bin");
        req.params.source = Some(BrowserSource::ClickMonitor);
        req.params.handoff_protocol = Some(2);
        req.params.items[0].request_headers = Some(std::collections::BTreeMap::from([(
            "Cookie".into(),
            "session=value".into(),
        )]));
        assert!(validate_request(&req).is_ok());
        req.params.items[0]
            .request_headers
            .as_mut()
            .unwrap()
            .insert("Host".into(), "other.example".into());
        assert!(validate_request(&req).is_err());
        req.params.items.clear();
        req.params.handoff_protocol = None;
        req.method = NativeMethod::CommitHandoff;
        req.params.handoff_id = Some(Uuid::new_v4().to_string());
        req.params.auto_start = Some(true);
        assert!(validate_request(&req).is_ok());
        req.params.handoff_id = Some("not-a-uuid".into());
        assert!(validate_request(&req).is_err());
    }

    fn request(url: &str) -> NativeRequest {
        NativeRequest {
            v: NATIVE_PROTOCOL_VERSION,
            id: Uuid::new_v4().to_string(),
            method: NativeMethod::AddDownloads,
            params: NativeParams {
                source: Some(BrowserSource::ContextMenu),
                items: vec![BrowserDownloadItem {
                    request_headers: None,
                    expected_sha256: None,
                    url: url.to_string(),
                    suggested_file_name: None,
                    expected_bytes: None,
                    expected_mime: None,
                    expected_etag: None,
                    request_context: None,
                }],
                ..NativeParams::default()
            },
        }
    }

    #[test]
    fn accepts_http_downloads() {
        assert!(validate_request(&request("https://example.com/file.zip")).is_ok());
    }

    #[test]
    fn torrent_handoff_requires_its_own_method_and_does_not_accept_credentials() {
        let magnet = "magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef0123";
        assert!(validate_request(&request(magnet)).is_err());
        for url in [magnet, "https://example.com/file.torrent?token=1"] {
            let mut req = request(url);
            req.method = NativeMethod::AddTorrents;
            assert!(validate_request(&req).is_ok());
            req.params.items[0].request_context = Some(crate::model::BrowserRequestContext {
                origin: None,
                cookie: Some("session=secret".into()),
                ..Default::default()
            });
            assert!(validate_request(&req).is_err());
        }
        let mut req = request("file:///C:/secret.torrent");
        req.method = NativeMethod::AddTorrents;
        assert!(validate_request(&req).is_err());
        req.params.items[0].url = "https://example.com/file.zip".into();
        assert!(validate_request(&req).is_err());
    }

    #[test]
    fn rejects_non_http_schemes() {
        assert!(validate_request(&request("file:///C:/secret.txt")).is_err());
        assert!(validate_request(&request("javascript:alert(1)")).is_err());
    }

    #[test]
    fn a_prompt_reservation_names_one_http_download_and_its_handoff() {
        let mut req = request("https://example.com/file.zip");
        req.method = NativeMethod::ReservePrompt;
        req.params.source = None;
        assert!(validate_request(&req).is_err(), "handoff id required");
        req.params.handoff_id = Some(Uuid::new_v4().to_string());
        assert!(validate_request(&req).is_ok());
        req.params.items.push(req.params.items[0].clone());
        assert!(validate_request(&req).is_err(), "one download");
        let mut ftp = request("ftp://example.com/file.zip");
        ftp.method = NativeMethod::ReservePrompt;
        ftp.params.handoff_id = req.params.handoff_id.clone();
        assert!(validate_request(&ftp).is_err());
    }

    #[test]
    fn validates_connection_and_control_options() {
        let mut req = request("https://example.com/file.zip");
        req.params.connections = Some(32);
        assert!(validate_request(&req).is_ok());
        req.params.connections = Some(33);
        assert!(validate_request(&req).is_err());
        req.method = NativeMethod::ControlDownload;
        req.params = NativeParams {
            download_id: Some(Uuid::new_v4()),
            action: Some(DownloadAction::Pause),
            ..NativeParams::default()
        };
        assert!(validate_request(&req).is_ok());
        req.params.action = None;
        assert!(validate_request(&req).is_err());
        req.method = NativeMethod::GetDownloads;
        assert!(validate_request(&req).is_err());
        req.params = NativeParams::default();
        assert!(validate_request(&req).is_ok());
    }

    #[test]
    fn validates_sync_browser_download_across_phases_and_rejects_bad_inputs() {
        let mut req = NativeRequest {
            v: NATIVE_PROTOCOL_VERSION,
            id: Uuid::new_v4().to_string(),
            method: NativeMethod::SyncBrowserDownload,
            params: NativeParams {
                handoff_id: Some(Uuid::new_v4().to_string()),
                phase: Some(BrowserDeliveryPhase::Start),
                source: Some(BrowserSource::ClickMonitor),
                url: Some("blob:https://wetransfer.com/uuid-123".into()),
                suggested_file_name: Some("kit.zip".into()),
                reason: Some("STAGE_HTTP_ERROR".into()),
                ..NativeParams::default()
            },
        };
        assert!(validate_request(&req).is_ok());
        req.params.url = Some("data:text/plain;base64,SGVsbG8=".into());
        assert!(validate_request(&req).is_ok());
        req.params.url = Some("file:///C:/secret.txt".into());
        assert!(validate_request(&req).is_err());
        req.params.url = Some("https://wetransfer.com/download/local-bartender".into());
        req.params.reason = Some("bad reason".into());
        assert!(validate_request(&req).is_err());
        req.params.reason = Some("NOT_HTTP".into());
        req.params.phase = Some(BrowserDeliveryPhase::Complete);
        assert!(
            validate_request(&req).is_err(),
            "Complete requires sourcePath"
        );
        req.params.source_path = Some("C:\\Users\\test\\Downloads\\kit.zip".into());
        assert!(validate_request(&req).is_ok());
        req.params.source_path = Some("C:\\bad\npath".into());
        assert!(validate_request(&req).is_err());
        req.params.source_path = Some("C:\\Users\\test\\Downloads\\kit.zip".into());
        req.method = NativeMethod::Ping;
        assert!(validate_request(&req).is_err());

        // Stream phases validation.
        let mut stream_req = NativeRequest {
            v: NATIVE_PROTOCOL_VERSION,
            id: Uuid::new_v4().to_string(),
            method: NativeMethod::SyncBrowserDownload,
            params: NativeParams {
                handoff_id: Some(Uuid::new_v4().to_string()),
                phase: Some(BrowserDeliveryPhase::StreamBegin),
                source: Some(BrowserSource::ClickMonitor),
                url: Some("https://wetransfer.com/download/local-bartender".into()),
                suggested_file_name: Some("kit.zip".into()),
                ..NativeParams::default()
            },
        };
        assert!(validate_request(&stream_req).is_ok());
        stream_req.params.chunk_base64 = Some("QQ==".into());
        assert!(
            validate_request(&stream_req).is_err(),
            "chunk data rejected outside StreamChunk"
        );
        stream_req.params.phase = Some(BrowserDeliveryPhase::StreamChunk);
        assert!(
            validate_request(&stream_req).is_err(),
            "StreamChunk requires chunkSeq"
        );
        stream_req.params.chunk_seq = Some(0);
        assert!(validate_request(&stream_req).is_ok());
        stream_req.params.chunk_base64 = Some("a".repeat(360_001));
        assert!(
            validate_request(&stream_req).is_err(),
            "oversized chunk rejected"
        );
        stream_req.params.chunk_base64 = None;
        stream_req.params.chunk_seq = None;
        stream_req.params.phase = Some(BrowserDeliveryPhase::StreamFinish);
        assert!(validate_request(&stream_req).is_ok());
        stream_req.params.phase = Some(BrowserDeliveryPhase::StreamAbort);
        assert!(validate_request(&stream_req).is_ok());
    }
}
