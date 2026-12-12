use std::{
    ffi::OsString,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::TcpStream,
    thread,
    time::Duration,
};

use crate::native_protocol::{
    validate_request, BrowserBridgeConfig, BrowserBridgeEnvelope, NativeMethod, NativeRequest,
    NativeResponse, MAX_NATIVE_REQUEST_BYTES, MAX_NATIVE_RESPONSE_BYTES,
};

pub const CHROMIUM_EXTENSION_ID: &str = "fkmedfamaoejlhddajndhjemiedmnldh";
pub const CHROMIUM_STORE_EXTENSION_ID: &str = "ccmbmcgihlemlheldpkgnidgohlkaipb";
pub const FIREFOX_EXTENSION_ID: &str = "browser@braid.rrmtools.uk";
pub const LOCAL_FIREFOX_EXTENSION_ID: &str = "{bb4d3986-35bd-4e55-bbcb-bb7f67894086}";

pub fn is_browser_invocation() -> bool {
    is_browser_invocation_args(std::env::args_os().skip(1))
}

fn is_browser_invocation_args(args: impl IntoIterator<Item = OsString>) -> bool {
    let chromium_origins = [
        format!("chrome-extension://{CHROMIUM_EXTENSION_ID}/"),
        format!("chrome-extension://{CHROMIUM_STORE_EXTENSION_ID}/"),
    ];
    args.into_iter().any(|argument| {
        let argument = argument.to_string_lossy();
        chromium_origins
            .iter()
            .any(|origin| argument == origin.as_str())
            || argument == FIREFOX_EXTENSION_ID
            || argument == LOCAL_FIREFOX_EXTENSION_ID
    })
}

pub fn run() {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let stdout = io::stdout();
    let mut output = stdout.lock();

    loop {
        let payload = match read_native_message(&mut input) {
            Ok(Some(payload)) => payload,
            Ok(None) => break,
            Err(message) => {
                let response = NativeResponse::failure("", "BAD_REQUEST", message);
                let _ = write_native_message(&mut output, &response);
                break;
            }
        };
        let response = handle_payload(&payload);
        if write_native_message(&mut output, &response).is_err() {
            break;
        }
    }
}

fn handle_payload(payload: &[u8]) -> NativeResponse {
    let request = match serde_json::from_slice::<NativeRequest>(payload) {
        Ok(request) => request,
        Err(error) => {
            return NativeResponse::failure(
                "",
                "BAD_REQUEST",
                format!("Invalid native message: {error}"),
            )
        }
    };
    if let Err(message) = validate_request(&request) {
        return NativeResponse::failure(request.id, "BAD_REQUEST", message);
    }
    let id = request.id.clone();
    match forward_request(request) {
        Ok(response) => response,
        Err(message) => NativeResponse::failure(id, "APP_UNAVAILABLE", message),
    }
}

fn forward_request(request: NativeRequest) -> Result<NativeResponse, String> {
    forward_request_with(request, read_bridge_config, launch_fetchrail, || {
        crate::platform::app_data_dir()
            .is_ok_and(|dir| crate::engine::closed_app_has_prompt_room(&dir))
    })
}

enum BridgeError {
    Unreachable,
    StaleBridge(String),
    Failed(String),
}

fn forward_request_with(
    request: NativeRequest,
    mut read_config: impl FnMut() -> Result<BrowserBridgeConfig, String>,
    mut launch: impl FnMut() -> Result<(), String>,
    prompt_room: impl FnOnce() -> bool,
) -> Result<NativeResponse, String> {
    // WebView2 and companion deployment can take several seconds on a cold start.
    let mut prompt_room = Some(prompt_room);
    let mut launched = false;
    let mut stale_token: Option<String> = None;
    let read_only = matches!(
        request.method,
        NativeMethod::Ping
            | NativeMethod::GetDownloads
            | NativeMethod::GetHandoff
            | NativeMethod::ReservePrompt
    ) || (request.method == NativeMethod::SyncBrowserDownload
        && request.params.phase == Some(crate::native_protocol::BrowserDeliveryPhase::Status));
    for attempt in 0..100 {
        if let Ok(config) = read_config() {
            if stale_token.as_deref() != Some(config.token.as_str()) {
                match send_verified(&config, &request) {
                    Ok(response) => return Ok(response),
                    Err(BridgeError::Unreachable) => {
                        if !launched {
                            stale_token = Some(config.token);
                        }
                    }
                    Err(BridgeError::StaleBridge(_)) if !launched => {
                        stale_token = Some(config.token);
                    }
                    Err(BridgeError::Failed(_)) if read_only && attempt < 2 => {
                        if !launched {
                            stale_token = Some(config.token);
                        }
                    }
                    Err(BridgeError::StaleBridge(message) | BridgeError::Failed(message)) => {
                        return Err(message);
                    }
                }
            }
        }
        if !launched {
            // A closed app has no waiting prompt; asking must not start it.
            if request.method == NativeMethod::ReservePrompt {
                let room = prompt_room.take().is_some_and(|check| check());
                return Ok(NativeResponse::success(
                    request.id,
                    serde_json::json!({ "room": room }),
                ));
            }
            launch()?;
            launched = true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err("Fetchrail did not start its browser bridge in time.".into())
}

fn send_verified(
    config: &BrowserBridgeConfig,
    request: &NativeRequest,
) -> Result<NativeResponse, BridgeError> {
    if request.method == NativeMethod::Ping {
        return send_to_bridge(config, request);
    }
    // A previous app's port can belong to another listener. Confirm the
    // bridge before sending request URLs, headers, or other private data.
    let probe = NativeRequest {
        v: request.v,
        id: uuid::Uuid::new_v4().to_string(),
        method: NativeMethod::Ping,
        params: Default::default(),
    };
    let probe_response = send_to_bridge(config, &probe).map_err(|error| match error {
        BridgeError::Failed(message) => BridgeError::StaleBridge(message),
        other => other,
    })?;
    if !probe_response.ok {
        return Err(BridgeError::StaleBridge(
            "Fetchrail did not accept the bridge probe.".into(),
        ));
    }
    match send_to_bridge(config, request) {
        // A missing or unreadable reply cannot establish that a write failed.
        Err(BridgeError::StaleBridge(message)) => Err(BridgeError::Failed(message)),
        result => result,
    }
}

fn send_to_bridge(
    config: &BrowserBridgeConfig,
    request: &NativeRequest,
) -> Result<NativeResponse, BridgeError> {
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], config.port));
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(200)) else {
        return Err(BridgeError::Unreachable);
    };
    let read_wait = if matches!(
        request.method,
        NativeMethod::Ping | NativeMethod::ReservePrompt
    ) {
        Duration::from_secs(3)
    } else {
        Duration::from_secs(30)
    };
    stream.set_read_timeout(Some(read_wait)).map_err(|error| {
        BridgeError::Failed(format!("Could not configure Fetchrail connection: {error}"))
    })?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| {
            BridgeError::Failed(format!("Could not configure Fetchrail connection: {error}"))
        })?;
    let envelope = BrowserBridgeEnvelope {
        token: config.token.clone(),
        request: request.clone(),
    };
    let mut bytes = serde_json::to_vec(&envelope).map_err(|error| {
        BridgeError::Failed(format!(
            "Could not encode Fetchrail browser request: {error}"
        ))
    })?;
    bytes.push(b'\n');
    stream.write_all(&bytes).map_err(|error| {
        BridgeError::Failed(format!("Could not send request to Fetchrail: {error}"))
    })?;

    let mut reader = BufReader::new(stream).take((MAX_NATIVE_RESPONSE_BYTES + 1) as u64);
    let mut response = Vec::new();
    reader.read_until(b'\n', &mut response).map_err(|error| {
        BridgeError::Failed(format!("Could not read Fetchrail response: {error}"))
    })?;
    if response.is_empty() {
        return Err(BridgeError::StaleBridge(
            "Fetchrail closed the browser connection before replying.".into(),
        ));
    }
    if response.len() > MAX_NATIVE_RESPONSE_BYTES {
        return Err(BridgeError::Failed(
            "Fetchrail returned an oversized browser response.".into(),
        ));
    }
    let parsed: NativeResponse =
        serde_json::from_slice(response.trim_ascii()).map_err(|error| {
            BridgeError::StaleBridge(format!(
                "Fetchrail returned an invalid browser response: {error}"
            ))
        })?;
    if parsed.v != request.v || parsed.id != request.id {
        return Err(BridgeError::StaleBridge(
            "Fetchrail returned a mismatched browser response.".into(),
        ));
    }
    if !parsed.ok
        && parsed
            .error
            .as_ref()
            .is_some_and(|error| error.code == "UNAUTHORIZED")
    {
        return Err(BridgeError::StaleBridge(
            "Browser bridge authentication failed.".into(),
        ));
    }
    Ok(parsed)
}

fn read_bridge_config() -> Result<BrowserBridgeConfig, String> {
    let path = crate::platform::app_data_dir()?.join("browser-bridge.json");
    let bytes =
        fs::read(path).map_err(|error| format!("Browser bridge state is unavailable: {error}"))?;
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("Browser bridge state is invalid: {error}"))
}

/// The port of a running app's bridge, as last published.
#[cfg(windows)]
pub(crate) fn bridge_port() -> Option<u16> {
    read_bridge_config().ok().map(|config| config.port)
}

fn launch_fetchrail() -> Result<(), String> {
    crate::platform::launch(&["--background"])
}

fn read_native_message(reader: &mut impl Read) -> Result<Option<Vec<u8>>, String> {
    let mut length = [0u8; 4];
    match reader.read_exact(&mut length) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(format!("Could not read native message length: {error}")),
    }
    let length = u32::from_le_bytes(length) as usize;
    if length == 0 || length > MAX_NATIVE_REQUEST_BYTES {
        return Err("Native message size is invalid.".into());
    }
    let mut payload = vec![0u8; length];
    reader
        .read_exact(&mut payload)
        .map_err(|error| format!("Could not read native message: {error}"))?;
    Ok(Some(payload))
}

fn write_native_message(writer: &mut impl Write, response: &NativeResponse) -> Result<(), String> {
    let payload = serde_json::to_vec(response)
        .map_err(|error| format!("Could not encode native response: {error}"))?;
    if payload.len() > MAX_NATIVE_RESPONSE_BYTES {
        return Err("Native response is too large.".into());
    }
    let length =
        u32::try_from(payload.len()).map_err(|_| "Native response is too large.".to_string())?;
    writer
        .write_all(&length.to_le_bytes())
        .and_then(|_| writer.write_all(&payload))
        .and_then(|_| writer.flush())
        .map_err(|error| format!("Could not write native response: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_browser_launch_arguments() {
        assert!(is_browser_invocation_args([OsString::from(format!(
            "chrome-extension://{CHROMIUM_EXTENSION_ID}/"
        ))]));
        assert!(is_browser_invocation_args([OsString::from(format!(
            "chrome-extension://{CHROMIUM_STORE_EXTENSION_ID}/"
        ))]));
        assert!(is_browser_invocation_args([
            OsString::from(r"C:\manifest\com.rrmtools.braid.firefox.json"),
            OsString::from(FIREFOX_EXTENSION_ID),
        ]));
        assert!(!is_browser_invocation_args([OsString::from(
            "--background",
        )]));
        assert!(!is_browser_invocation_args([OsString::from(
            "chrome-extension://arbitrary-extension-id/",
        )]));
    }

    #[test]
    fn cold_start_recovers_when_stale_bridge_port_is_reused_by_another_process() {
        use std::cell::RefCell;
        use std::net::TcpListener;
        use uuid::Uuid;

        // Foreign HTTP process occupying the previous session's ephemeral port.
        let foreign = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let foreign_port = foreign.local_addr().unwrap().port();
        let foreign_probe = thread::spawn(move || {
            let (mut stream, _) = foreign.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&mut stream).read_line(&mut line).unwrap();
            stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
                .unwrap();
            serde_json::from_str::<BrowserBridgeEnvelope>(line.trim()).unwrap()
        });

        let fresh = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let fresh_port = fresh.local_addr().unwrap().port();
        let fresh_token = "fresh-token".to_string();
        let expected_token = fresh_token.clone();
        let fresh_requests = thread::spawn(move || {
            (0..2)
                .map(|_| {
                    let (mut stream, _) = fresh.accept().unwrap();
                    let mut line = String::new();
                    BufReader::new(&mut stream).read_line(&mut line).unwrap();
                    let env: BrowserBridgeEnvelope = serde_json::from_str(line.trim()).unwrap();
                    assert_eq!(env.token, expected_token);
                    let reply = NativeResponse::success(
                        env.request.id.clone(),
                        serde_json::json!({ "capabilities": ["addDownloads"] }),
                    );
                    writeln!(stream, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
                    env.request.method
                })
                .collect::<Vec<_>>()
        });

        let active = RefCell::new(BrowserBridgeConfig {
            port: foreign_port,
            token: "stale-token".into(),
        });
        let mut launches = 0usize;
        let req: NativeRequest = serde_json::from_value(serde_json::json!({
            "v": 1,
            "id": Uuid::new_v4().to_string(),
            "method": "addDownloads",
            "params": { "items": [{ "url": "https://example.test/fixture?sig=private" }] }
        }))
        .unwrap();
        let response = forward_request_with(
            req,
            || Ok(active.borrow().clone()),
            || {
                launches += 1;
                *active.borrow_mut() = BrowserBridgeConfig {
                    port: fresh_port,
                    token: fresh_token.clone(),
                };
                Ok(())
            },
            || true,
        )
        .expect("foreign process on stale port must launch Fetchrail and connect to fresh bridge");
        assert!(response.ok);
        assert_eq!(launches, 1);
        let probe = foreign_probe.join().unwrap().request;
        assert_eq!(probe.method, NativeMethod::Ping);
        assert!(probe.params.items.is_empty());
        assert_eq!(
            fresh_requests.join().unwrap(),
            [NativeMethod::Ping, NativeMethod::AddDownloads]
        );
    }
}
