//! Synthetic loopback tests for the native-host pool; no desktop or browser state.
use super::*;
use std::net::TcpListener;
use std::thread::JoinHandle;
use uuid::Uuid;

fn request(method: &str) -> NativeRequest {
    let mut params = serde_json::json!({});
    if method == "controlDownload" {
        params = serde_json::json!({ "downloadId": Uuid::new_v4(), "action": "resume" });
    }
    serde_json::from_value(serde_json::json!({
        "v": 1, "id": Uuid::new_v4(), "method": method, "params": params
    }))
    .unwrap()
}

// Expected requests on a single connection, then EOF. A final request can
// intentionally lose its reply, modelling an ambiguous completed mutation.
fn server(
    token: &str,
    expected: Vec<(NativeMethod, bool)>,
) -> (BrowserBridgeConfig, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let expected_token = token.to_owned();
    let thread = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        for (method, reply) in expected {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            let env: BrowserBridgeEnvelope = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(env.token, expected_token);
            assert_eq!(env.request.method, method);
            if !reply {
                return; // Force EOF after receiving the mutation.
            }
            let response = NativeResponse::success(env.request.id, serde_json::json!({}));
            writeln!(stream, "{}", serde_json::to_string(&response).unwrap()).unwrap();
        }
        line.clear();
        assert_eq!(
            reader.read_line(&mut line).unwrap(),
            0,
            "unexpected replay or stale-generation request"
        );
    });
    (
        BrowserBridgeConfig {
            port,
            token: token.to_owned(),
        },
        thread,
    )
}

fn send(
    conn: &mut Option<BridgeConnection>,
    config: &BrowserBridgeConfig,
    method: &str,
) -> Result<NativeResponse, String> {
    forward_request_pooled_with(
        request(method),
        conn,
        || Ok(config.clone()),
        || panic!("a verified running fixture must not launch another app"),
        || panic!("not a prompt probe"),
    )
}

#[test]
fn new_published_generation_never_receives_mutation_on_old_socket() {
    let (old, old_server) = server("old", vec![(NativeMethod::Ping, true)]);
    let (new, new_server) = server(
        "new",
        vec![
            (NativeMethod::Ping, true),
            (NativeMethod::ControlDownload, true),
        ],
    );
    let mut conn = None;
    assert!(send(&mut conn, &old, "ping").unwrap().ok);
    assert!(send(&mut conn, &new, "controlDownload").unwrap().ok);
    drop(conn);
    old_server.join().unwrap();
    new_server.join().unwrap();
}

#[test]
fn idle_expired_connection_is_replaced_before_mutation() {
    // Same published generation and listener; accept a second connection when
    // the first has deliberately exceeded the client pool's idle deadline.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let config = BrowserBridgeConfig {
        port: listener.local_addr().unwrap().port(),
        token: "same".into(),
    };
    let thread = thread::spawn(move || {
        for methods in [
            vec![NativeMethod::Ping],
            vec![NativeMethod::Ping, NativeMethod::ControlDownload],
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            for method in methods {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                let env: BrowserBridgeEnvelope = serde_json::from_str(line.trim()).unwrap();
                assert_eq!(env.token, "same");
                assert_eq!(env.request.method, method);
                let response = NativeResponse::success(env.request.id, serde_json::json!({}));
                writeln!(stream, "{}", serde_json::to_string(&response).unwrap()).unwrap();
            }
            assert_eq!(reader.read_line(&mut String::new()).unwrap(), 0);
        }
    });
    let mut conn = None;
    assert!(send(&mut conn, &config, "ping").unwrap().ok);
    conn.as_mut().unwrap().last_reply = Instant::now() - REUSE_IDLE_LIMIT;
    assert!(send(&mut conn, &config, "controlDownload").unwrap().ok);
    drop(conn);
    thread.join().unwrap();
}

#[test]
fn mutation_without_reply_is_not_replayed() {
    let (config, server) = server(
        "same",
        vec![
            (NativeMethod::Ping, true),
            (NativeMethod::ControlDownload, false),
        ],
    );
    let mut conn = None;
    assert!(send(&mut conn, &config, "ping").unwrap().ok);
    assert!(send(&mut conn, &config, "controlDownload").is_err());
    assert!(conn.is_none());
    server.join().unwrap();
}

#[test]
fn partial_frame_write_failure_is_ambiguous_not_unreachable() {
    struct Broken {
        first: usize,
    }
    impl Write for Broken {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.first == 0 {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            Ok(std::mem::take(&mut self.first).min(data.len()))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    assert!(matches!(
        write_request(&mut Broken { first: 0 }, b"request\n"),
        Err(BridgeError::Unreachable)
    ));
    assert!(matches!(
        write_request(&mut Broken { first: 3 }, b"request\n"),
        Err(BridgeError::Failed(_))
    ));
}
