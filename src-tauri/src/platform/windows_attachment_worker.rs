//! Run attachment policy in a disposable process. A cancelled, timed out,
//! crashed, or malformed worker never grants approval to publish a download.
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    os::windows::{ffi::OsStrExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

const WORKER_ARG: &str = "--attachment-worker";
const MAX_REQUEST: u64 = 64 * 1024;
const MAX_REPLY: usize = 4096;
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);
static WORKERS: LazyLock<Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(4)));
static STANDBY: LazyLock<Mutex<Option<ChildGuard>>> = LazyLock::new(|| Mutex::new(None));

fn allow_prewarm() -> bool {
    if cfg!(test) {
        return false;
    }
    #[cfg(feature = "test-tools")]
    {
        if std::env::var("FETCHRAIL_TEST_PREPIN").is_ok_and(|value| value == "0")
            || std::env::var("FETCHRAIL_TEST_ATTACHMENT_SUPERVISION")
                .is_ok_and(|value| value == "1")
        {
            return false;
        }
    }
    true
}

fn spawn_worker_process() -> io::Result<ChildGuard> {
    Ok(ChildGuard(
        Command::new(std::env::current_exe()?)
            .arg(WORKER_ARG)
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    ))
}

/// Pre-warm one disposable worker process with COM + AttachmentServices initialized
/// so approval at download completion has zero spawn/COM latency.
pub(crate) fn warm_standby() {
    if !allow_prewarm() {
        return;
    }
    let mut slot = STANDBY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = slot.as_mut() {
        if existing.0.try_wait().ok().flatten().is_none() {
            return;
        }
        *slot = None;
    }
    if let Ok(child) = spawn_worker_process() {
        *slot = Some(child);
    }
}

/// Reap any idle pre-warmed worker on app shutdown.
pub(crate) fn shutdown_standby() {
    let child = STANDBY.lock().unwrap_or_else(|e| e.into_inner()).take();
    drop(child);
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    path: PathBuf,
    source: String,
    file_name: String,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "camelCase", deny_unknown_fields)]
enum Reply {
    Save {},
    Approved {},
    Failed { message: String },
}

#[cfg(feature = "test-tools")]
struct SupervisionFixture {
    root: PathBuf,
    cancel: bool,
}
#[cfg(feature = "test-tools")]
impl SupervisionFixture {
    fn read(request: &Request) -> io::Result<Option<Self>> {
        if !std::env::var("FETCHRAIL_TEST_ATTACHMENT_SUPERVISION").is_ok_and(|value| value == "1") {
            return Ok(None);
        }
        let root = crate::platform::test_root()
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("Attachment fixture requires an isolated test root"))?
            .canonicalize()?;
        let path = request.path.canonicalize()?;
        if !path.starts_with(&root) || !path.is_file() {
            return Err(io::Error::other(
                "Attachment fixture candidate must be inside its test root",
            ));
        }
        let control = root.join("attachment-supervision-fixture");
        let metadata = std::fs::symlink_metadata(&control)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > 16 {
            return Err(io::Error::other("Invalid attachment fixture control"));
        }
        let cancel = match std::fs::read_to_string(control)?.trim() {
            "off" => return Ok(None),
            "cancel" => true,
            "timeout" => false,
            _ => return Err(io::Error::other("Invalid attachment fixture control")),
        };
        Ok(Some(Self { root, cancel }))
    }
    fn record_child(&self) -> io::Result<()> {
        let name = if self.cancel {
            "attachment-worker-cancel.pid"
        } else {
            "attachment-worker-timeout.pid"
        };
        let mut marker = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.root.join(name))?;
        writeln!(marker, "{}", std::process::id())
    }
}

struct ComGuard;
impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe {
            windows::Win32::System::Com::CoUninitialize();
        }
    }
}

struct ComSession {
    // Field drop order is declaration order: release IAttachmentExecute
    // before calling CoUninitialize().
    attachment: windows::Win32::UI::Shell::IAttachmentExecute,
    _com: ComGuard,
}

impl ComSession {
    fn init() -> io::Result<Self> {
        use windows::{
            core::GUID,
            Win32::{
                System::Com::{
                    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER,
                    COINIT_APARTMENTTHREADED,
                },
                UI::Shell::{AttachmentServices, IAttachmentExecute},
            },
        };
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED)
                .ok()
                .map_err(io::Error::other)?;
            let com = ComGuard;
            let attachment: IAttachmentExecute =
                CoCreateInstance(&AttachmentServices, None, CLSCTX_INPROC_SERVER)
                    .map_err(io::Error::other)?;
            attachment
                .SetClientGuid(&GUID::from_u128(0xa02d0d22_8f98_4a53_b510_92a6897cdfd5))
                .map_err(io::Error::other)?;
            Ok(Self {
                attachment,
                _com: com,
            })
        }
    }

    fn execute(
        &self,
        request: &Request,
        mut saving: impl FnMut() -> io::Result<()>,
    ) -> io::Result<()> {
        use windows::core::PCWSTR;
        let path: Vec<u16> = request
            .path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let source: Vec<u16> = request.source.encode_utf16().chain(Some(0)).collect();
        let name: Vec<u16> = request.file_name.encode_utf16().chain(Some(0)).collect();
        if [&path, &source, &name]
            .iter()
            .any(|value| value[..value.len() - 1].contains(&0))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Attachment request contains a null character",
            ));
        }
        unsafe {
            self.attachment
                .SetLocalPath(PCWSTR(path.as_ptr()))
                .map_err(io::Error::other)?;
            self.attachment
                .SetFileName(PCWSTR(name.as_ptr()))
                .map_err(io::Error::other)?;
            self.attachment
                .SetSource(PCWSTR(source.as_ptr()))
                .map_err(io::Error::other)?;
            saving()?;
            self.attachment.Save().map_err(io::Error::other)?;
        }
        Ok(())
    }
}

#[cfg(test)]
fn check(request: &Request, saving: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    ComSession::init()?.execute(request, saving)
}

fn emit(reply: &Reply) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, reply)?;
    stdout.write_all(b"\n")?;
    stdout.flush()
}

/// Must run before normal app, preview, native-host, or single-instance startup.
/// Only the parent process receives the bounded request and approval result.
pub fn run_attachment_worker() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(WORKER_ARG)) {
        return None;
    }
    if args.next().is_some() {
        return Some(2);
    }
    let result = (|| {
        // Initialize COM and AttachmentServices while waiting for stdin so a
        // pre-warmed worker is ready to execute Save immediately upon request.
        let com = ComSession::init();
        let mut bytes = Vec::new();
        io::stdin()
            .lock()
            .take(MAX_REQUEST + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_REQUEST {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Attachment request is too large",
            ));
        }
        let request: Request = serde_json::from_slice(&bytes)?;
        let com = com?;
        #[cfg(feature = "test-tools")]
        let fixture = SupervisionFixture::read(&request)?;
        com.execute(&request, || {
            #[cfg(feature = "test-tools")]
            if let Some(fixture) = &fixture {
                fixture.record_child()?;
            }
            emit(&Reply::Save {})?;
            #[cfg(feature = "test-tools")]
            if fixture.is_some() {
                // Simulate an unresponsive policy provider in the actual child.
                // Even if its parent fails to reap it, this path can never approve.
                std::thread::sleep(Duration::from_secs(30));
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Attachment fixture hold ended without approval",
                ));
            }
            Ok(())
        })?;
        emit(&Reply::Approved {})
    })();
    Some(match result {
        Ok(()) => 0,
        Err(error) => {
            let message: String = error.to_string().chars().take(512).collect();
            let _ = emit(&Reply::Failed { message });
            1
        }
    })
}

struct CancelOnDrop(CancellationToken);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}
struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        // Reap before releasing the approval slot, including caller cancellation.
        // The candidate must not be retried/published while its old scanner runs.
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct Protocol {
    saving: bool,
    approved: bool,
}
impl Protocol {
    fn accept(&mut self, reply: Reply) -> io::Result<bool> {
        match reply {
            Reply::Save {} if !self.saving && !self.approved => {
                self.saving = true;
                Ok(true)
            }
            Reply::Approved {} if self.saving && !self.approved => {
                self.approved = true;
                Ok(false)
            }
            Reply::Failed { message } if !self.approved => Err(io::Error::other(format!(
                "Windows attachment approval failed: {message}"
            ))),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid attachment worker response",
            )),
        }
    }
    fn finish(&self, successful_exit: bool) -> io::Result<()> {
        if successful_exit && self.saving && self.approved {
            Ok(())
        } else {
            Err(io::Error::other(
                "Windows attachment worker exited without approval",
            ))
        }
    }
}

fn supervise(
    request: Vec<u8>,
    cancel: &CancellationToken,
    timeout: Duration,
    mut saving: impl FnMut(),
) -> io::Result<()> {
    use std::io::BufRead;
    if cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let taken = if allow_prewarm() {
        let mut slot = STANDBY.lock().unwrap_or_else(|e| e.into_inner());
        slot.take()
            .and_then(|mut child| child.0.try_wait().ok().flatten().is_none().then_some(child))
    } else {
        None
    };
    let mut child = match taken {
        Some(child) => child,
        None => spawn_worker_process()?,
    };
    let mut input = child
        .0
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("Attachment request pipe is unavailable"))?;
    let output = child
        .0
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("Attachment result pipe is unavailable"))?;
    // A child held during process startup must not make a full stdin pipe hide
    // cancellation. The writer unblocks when the supervised child exits/is killed.
    let mut writer = Some(
        std::thread::Builder::new()
            .name("attachment-request".into())
            .spawn(move || input.write_all(&request))?,
    );
    // Event-driven pipe reader eliminates the 25 ms polling delay while bounding
    // total reply bytes identically. Killing the child closes stdout and unblocks it.
    let (reply_tx, reply_rx) = std::sync::mpsc::channel::<io::Result<Option<Vec<u8>>>>();
    let reader = std::thread::Builder::new()
        .name("attachment-reply".into())
        .spawn(move || {
            let mut reader = io::BufReader::new(output.take((MAX_REPLY + 1) as u64));
            let mut total = 0usize;
            loop {
                let mut line = Vec::new();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) => {
                        let _ = reply_tx.send(Ok(None));
                        break;
                    }
                    Ok(n) => {
                        total += n;
                        if total > MAX_REPLY {
                            let _ = reply_tx.send(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "Attachment worker response is too large",
                            )));
                            break;
                        }
                        if !line.ends_with(b"\n") {
                            let _ = reply_tx.send(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "Incomplete attachment worker response",
                            )));
                            break;
                        }
                        line.pop();
                        if reply_tx.send(Ok(Some(line))).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        let _ = reply_tx.send(Err(error));
                        break;
                    }
                }
            }
        })?;
    let deadline = Instant::now() + timeout;
    let mut protocol = Protocol::default();
    let outcome = loop {
        if cancel.is_cancelled() {
            break Err(io::ErrorKind::Interrupted.into());
        }
        let now = Instant::now();
        if now >= deadline {
            break Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Windows attachment approval timed out; the file was not published",
            ));
        }
        let wait = (deadline - now).min(Duration::from_millis(50));
        match reply_rx.recv_timeout(wait) {
            Ok(Ok(Some(line))) => {
                let reply: Reply = match serde_json::from_slice(&line) {
                    Ok(reply) => reply,
                    Err(error) => break Err(error.into()),
                };
                match protocol.accept(reply) {
                    Ok(true) => saving(),
                    Ok(false) => {}
                    Err(error) => break Err(error),
                }
            }
            Ok(Ok(None)) => {
                let status = match child.0.wait() {
                    Ok(status) => status,
                    Err(error) => break Err(error),
                };
                break (|| {
                    if let Some(writer) = writer.take() {
                        writer
                            .join()
                            .map_err(|_| io::Error::other("Attachment request writer failed"))??;
                    }
                    protocol.finish(status.success())
                })();
            }
            Ok(Err(error)) => break Err(error),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let status = match child.0.wait() {
                    Ok(status) => status,
                    Err(error) => break Err(error),
                };
                break (|| {
                    if let Some(writer) = writer.take() {
                        writer
                            .join()
                            .map_err(|_| io::Error::other("Attachment request writer failed"))??;
                    }
                    protocol.finish(status.success())
                })();
            }
        }
    };
    // Ensure child is reaped before waiting on pipe helper threads.
    if outcome.is_err() {
        drop(child);
        if let Some(writer) = writer.take() {
            let _ = writer.join();
        }
    }
    let _ = reader.join();
    outcome
}

pub(super) async fn approve(
    path: &Path,
    url: &str,
    file_name: &str,
    cancel: &CancellationToken,
    health: Option<Arc<crate::health::Health>>,
    #[cfg(feature = "test-tools")] trace: Option<Arc<crate::engine::trace::Trace>>,
) -> io::Result<()> {
    let mut source = url::Url::parse(url).map_err(io::Error::other)?;
    let _ = source.set_username("");
    let _ = source.set_password(None);
    source.set_query(None);
    source.set_fragment(None);
    let request = Request {
        path: path.to_path_buf(),
        source: source.to_string(),
        file_name: file_name.to_string(),
    };
    let bytes = serde_json::to_vec(&request)?;
    if bytes.len() as u64 > MAX_REQUEST {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Attachment request is too large",
        ));
    }
    #[cfg(feature = "test-tools")]
    let fixture = SupervisionFixture::read(&request)?;
    let timeout = APPROVAL_TIMEOUT;
    #[cfg(feature = "test-tools")]
    let timeout = if fixture.is_some() {
        Duration::from_secs(5)
    } else {
        timeout
    };
    let permit = tokio::select! {
        _ = cancel.cancelled() => return Err(io::ErrorKind::Interrupted.into()),
        permit = WORKERS.clone().acquire_owned() => permit.map_err(io::Error::other)?,
    };
    let worker_cancel = cancel.child_token();
    let _cancel_on_drop = CancelOnDrop(worker_cancel.clone());
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut setup = health
            .as_deref()
            .map(|h| h.guard(crate::health::Phase::AttachmentSetup));
        let mut save = None;
        #[cfg(feature = "test-tools")]
        let mut setup_trace = trace
            .as_deref()
            .map(|t| t.guard(crate::engine::trace::Phase::AttachmentSetup));
        #[cfg(feature = "test-tools")]
        let mut save_trace = None;
        let saving = || {
            drop(setup.take());
            save = health
                .as_deref()
                .map(|h| h.guard(crate::health::Phase::AttachmentSave));
            #[cfg(feature = "test-tools")]
            {
                drop(setup_trace.take());
                save_trace = trace
                    .as_deref()
                    .map(|t| t.guard(crate::engine::trace::Phase::AttachmentSave));
                if fixture.as_ref().is_some_and(|fixture| fixture.cancel) {
                    worker_cancel.cancel();
                }
            }
        };
        #[cfg(not(test))]
        let result = supervise(bytes, &worker_cancel, timeout, saving);
        // Rust test binaries do not enter the app's early helper dispatcher. Keep
        // the existing real-COM regression tests; release/preview always isolate.
        #[cfg(test)]
        let result = {
            let _ = (bytes, timeout);
            let mut saving = saving;
            if worker_cancel.is_cancelled() {
                Err(io::ErrorKind::Interrupted.into())
            } else {
                check(&request, || {
                    saving();
                    Ok(())
                })
            }
        };
        if worker_cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        result
    })
    .await
    .map_err(io::Error::other)?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancelled_supervisor_never_starts_approval() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = supervise(Vec::new(), &cancel, APPROVAL_TIMEOUT, || {
            panic!("Cancelled worker entered Save")
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }
    #[test]
    fn worker_exit_or_partial_protocol_never_grants_approval() {
        let mut protocol = Protocol::default();
        assert!(protocol.finish(true).is_err());
        assert!(serde_json::from_str::<Reply>(r#"{"event":"save","extra":true}"#).is_err());
        assert!(protocol.accept(Reply::Approved {}).is_err());
        assert!(protocol.accept(Reply::Save {}).unwrap());
        assert!(protocol.finish(true).is_err());
        assert!(!protocol.accept(Reply::Approved {}).unwrap());
        assert!(protocol.finish(false).is_err());
        assert!(protocol.finish(true).is_ok());
        assert!(protocol.accept(Reply::Approved {}).is_err());
    }
    #[test]
    fn explicit_denial_and_unrecognized_messages_fail_closed() {
        let mut protocol = Protocol::default();
        assert!(protocol
            .accept(Reply::Failed {
                message: "Policy rejected file".into()
            })
            .is_err());
        assert!(protocol.finish(true).is_err());
        assert!(serde_json::from_str::<Reply>(r#"{"event":"approved","extra":true}"#).is_err());
        assert!(serde_json::from_str::<Reply>(r#"{"event":"timeout"}"#).is_err());
    }
}
