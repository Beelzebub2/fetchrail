use std::{
    ffi::OsString,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::TcpStream,
    thread,
    time::{Duration, Instant},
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
    let mut conn: Option<BridgeConnection> = None;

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
        let response = handle_payload(&payload, &mut conn);
        if write_native_message(&mut output, &response).is_err() {
            break;
        }
    }
}

// The server closes its idle connection after 15 seconds. Leave a margin
// so a paused browser does not try a mutation on a knowingly expired socket.
const REUSE_IDLE_LIMIT: Duration = Duration::from_secs(10);

struct BridgeConnection {
    config: BrowserBridgeConfig,
    last_reply: Instant,
    writer: TcpStream,
    reader: BufReader<TcpStream>,
}

impl BridgeConnection {
    fn connect(config: &BrowserBridgeConfig) -> Result<Self, BridgeError> {
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], config.port));
        let Ok(stream) = TcpStream::connect_timeout(&address, Duration::from_millis(200)) else {
            return Err(BridgeError::Unreachable);
        };
        let _ = stream.set_nodelay(true);
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(|error| {
                BridgeError::Failed(format!("Could not configure Fetchrail connection: {error}"))
            })?;
        let reader = BufReader::new(stream.try_clone().map_err(|error| {
            BridgeError::Failed(format!("Could not configure Fetchrail connection: {error}"))
        })?);
        Ok(Self {
            config: config.clone(),
            last_reply: Instant::now(),
            writer: stream,
            reader,
        })
    }
}

fn is_read_only_request(request: &NativeRequest) -> bool {
    matches!(
        request.method,
        NativeMethod::Ping
            | NativeMethod::GetDownloads
            | NativeMethod::GetHandoff
            | NativeMethod::ReservePrompt
    ) || (request.method == NativeMethod::SyncBrowserDownload
        && request.params.phase == Some(crate::native_protocol::BrowserDeliveryPhase::Status))
}

fn handle_payload(payload: &[u8], conn: &mut Option<BridgeConnection>) -> NativeResponse {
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
    match forward_request_pooled(request, conn) {
        Ok(response) => response,
        Err(message) => NativeResponse::failure(id, "APP_UNAVAILABLE", message),
    }
}

fn forward_request_pooled(
    request: NativeRequest,
    conn: &mut Option<BridgeConnection>,
) -> Result<NativeResponse, String> {
    forward_request_pooled_with(request, conn, read_bridge_config, launch_fetchrail, || {
        crate::platform::app_data_dir()
            .is_ok_and(|dir| crate::engine::closed_app_has_prompt_room(&dir))
    })
}

fn forward_request_pooled_with(
    request: NativeRequest,
    conn: &mut Option<BridgeConnection>,
    mut read_config: impl FnMut() -> Result<BrowserBridgeConfig, String>,
    launch: impl FnMut() -> Result<(), String>,
    prompt_room: impl FnOnce() -> bool,
) -> Result<NativeResponse, String> {
    // A native host can outlive the desktop process. Revalidate the published
    // generation before sending any browser payload on a pooled connection.
    if conn.as_ref().is_some_and(|active| {
        active.last_reply.elapsed() >= REUSE_IDLE_LIMIT
            || !read_config().is_ok_and(|current| {
                current.port == active.config.port && current.token == active.config.token
            })
    }) {
        *conn = None;
    }
    let read_only = is_read_only_request(&request);
    if let Some(active) = conn.as_mut() {
        match send_on_connection(active, &request) {
            Ok(response) => return Ok(response),
            Err(BridgeError::Unreachable) => {
                // Write failed before the server received this request (e.g., idle close).
                *conn = None;
            }
            Err(BridgeError::StaleBridge(message) | BridgeError::Failed(message)) => {
                *conn = None;
                if !read_only {
                    return Err(message);
                }
            }
        }
    }
    let (response, new_conn) =
        forward_request_connecting_with(request, read_config, launch, prompt_room)?;
    *conn = new_conn;
    Ok(response)
}

#[derive(Debug)]
enum BridgeError {
    Unreachable,
    StaleBridge(String),
    Failed(String),
}

#[cfg(test)]
fn forward_request_with(
    request: NativeRequest,
    read_config: impl FnMut() -> Result<BrowserBridgeConfig, String>,
    launch: impl FnMut() -> Result<(), String>,
    prompt_room: impl FnOnce() -> bool,
) -> Result<NativeResponse, String> {
    forward_request_connecting_with(request, read_config, launch, prompt_room)
        .map(|(response, _)| response)
}

fn forward_request_connecting_with(
    request: NativeRequest,
    mut read_config: impl FnMut() -> Result<BrowserBridgeConfig, String>,
    mut launch: impl FnMut() -> Result<(), String>,
    prompt_room: impl FnOnce() -> bool,
) -> Result<(NativeResponse, Option<BridgeConnection>), String> {
    // WebView2 and companion deployment can take several seconds on a cold start.
    let mut prompt_room = Some(prompt_room);
    let mut launched = false;
    let mut stale_token: Option<String> = None;
    let read_only = is_read_only_request(&request);
    for attempt in 0..100 {
        if let Ok(config) = read_config() {
            if stale_token.as_deref() != Some(config.token.as_str()) {
                match send_verified(&config, &request) {
                    Ok((response, conn)) => return Ok((response, Some(conn))),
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
                return Ok((
                    NativeResponse::success(request.id, serde_json::json!({ "room": room })),
                    None,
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
) -> Result<(NativeResponse, BridgeConnection), BridgeError> {
    let mut conn = BridgeConnection::connect(config)?;
    if request.method == NativeMethod::Ping {
        let response = send_on_connection(&mut conn, request)?;
        return Ok((response, conn));
    }
    // A previous app's port can belong to another listener. Confirm the
    // bridge before sending request URLs, headers, or other private data.
    let probe = NativeRequest {
        v: request.v,
        id: uuid::Uuid::new_v4().to_string(),
        method: NativeMethod::Ping,
        params: Default::default(),
    };
    let probe_response = send_on_connection(&mut conn, &probe).map_err(|error| match error {
        BridgeError::Failed(message) => BridgeError::StaleBridge(message),
        other => other,
    })?;
    if !probe_response.ok {
        return Err(BridgeError::StaleBridge(
            "Fetchrail did not accept the bridge probe.".into(),
        ));
    }
    match send_on_connection(&mut conn, request) {
        // A missing or unreadable reply cannot establish that a write failed.
        Err(BridgeError::StaleBridge(message)) => Err(BridgeError::Failed(message)),
        Ok(response) => Ok((response, conn)),
        Err(other) => Err(other),
    }
}

fn send_on_connection(
    conn: &mut BridgeConnection,
    request: &NativeRequest,
) -> Result<NativeResponse, BridgeError> {
    let read_wait = if matches!(
        request.method,
        NativeMethod::Ping | NativeMethod::ReservePrompt
    ) {
        Duration::from_secs(3)
    } else {
        Duration::from_secs(30)
    };
    conn.reader
        .get_ref()
        .set_read_timeout(Some(read_wait))
        .map_err(|error| {
            BridgeError::Failed(format!("Could not configure Fetchrail connection: {error}"))
        })?;
    let envelope = BrowserBridgeEnvelope {
        token: conn.config.token.clone(),
        request: request.clone(),
    };
    let mut bytes = serde_json::to_vec(&envelope).map_err(|error| {
        BridgeError::Failed(format!(
            "Could not encode Fetchrail browser request: {error}"
        ))
    })?;
    bytes.push(b'\n');
    write_request(&mut conn.writer, &bytes)?;

    let mut response = Vec::new();
    let mut bounded = (&mut conn.reader).take((MAX_NATIVE_RESPONSE_BYTES + 1) as u64);
    bounded.read_until(b'\n', &mut response).map_err(|error| {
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
    conn.last_reply = Instant::now();
    Ok(parsed)
}

// A write_all error can follow a partial successful write. Only a disconnect
// before any bytes of this frame were accepted is safe to retry as unreachable.
fn write_request(writer: &mut impl Write, mut bytes: &[u8]) -> Result<(), BridgeError> {
    let mut sent = false;
    while !bytes.is_empty() {
        match writer.write(bytes) {
            Ok(0) => {
                return Err(BridgeError::Failed(
                    "Could not send request to Fetchrail: incomplete write.".into(),
                ))
            }
            Ok(count) => {
                sent = true;
                bytes = &bytes[count..];
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                if !sent
                    && matches!(
                        error.kind(),
                        io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::NotConnected
                    )
                {
                    return Err(BridgeError::Unreachable);
                }
                return Err(BridgeError::Failed(format!(
                    "Could not send request to Fetchrail: {error}"
                )));
            }
        }
    }
    Ok(())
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
mod pool_tests;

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
            let (mut stream, _) = fresh.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            (0..2)
                .map(|_| {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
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

    #[test]
    fn sequential_requests_reuse_one_verified_bridge_connection() {
        use std::net::TcpListener;
        use uuid::Uuid;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "keep-alive-token".to_string();
        let expected_token = token.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut seen = Vec::new();
            for _ in 0..4 {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let env: BrowserBridgeEnvelope = serde_json::from_str(line.trim()).unwrap();
                assert_eq!(env.token, expected_token);
                let reply = NativeResponse::success(
                    env.request.id.clone(),
                    serde_json::json!({ "capabilities": ["addDownloads"] }),
                );
                writeln!(stream, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
                seen.push(env.request.method);
            }
            seen
        });

        let config = BrowserBridgeConfig { port, token };
        let reqs = [
            serde_json::json!({
                "v": 1, "id": Uuid::new_v4().to_string(),
                "method": "addDownloads",
                "params": { "items": [{ "url": "https://example.test/file.bin" }] }
            }),
            serde_json::json!({
                "v": 1, "id": Uuid::new_v4().to_string(),
                "method": "syncBrowserDownload",
                "params": { "handoffId": Uuid::new_v4().to_string(), "phase": "status" }
            }),
            serde_json::json!({
                "v": 1, "id": Uuid::new_v4().to_string(),
                "method": "getDownloads",
                "params": {}
            }),
        ];
        let mut conn = None;
        for json in reqs {
            let req: NativeRequest = serde_json::from_value(json).unwrap();
            let result = forward_request_pooled_with(
                req,
                &mut conn,
                || Ok(config.clone()),
                || panic!("Existing listener must be reused"),
                || true,
            )
            .unwrap();
            assert!(result.ok);
        }
        drop(conn);
        assert_eq!(
            server.join().unwrap(),
            [
                NativeMethod::Ping,
                NativeMethod::AddDownloads,
                NativeMethod::SyncBrowserDownload,
                NativeMethod::GetDownloads,
            ]
        );
    }
}
