//! Pipelined disk writer with L1-hot inline SHA-256 hashing and group-commit sync
//! coalescing. Network tasks hash incoming chunks on the active core while hot in
//! L1 cache and queue recycled buffers to a background writer thread so `WriteFile`
//! syscalls overlap with network recv and hashing without cross-core hash stalls.
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{self, Seek, SeekFrom, Write},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    thread::JoinHandle,
};
use tokio::sync::{mpsc as async_mpsc, oneshot};

const PIPELINE_BUFFERS: usize = 4;
const MIN_BUFFER_BYTES: usize = 512 * 1024;
const MAX_BUFFER_BYTES: usize = 1024 * 1024;
const MAX_POOLED_BUFFERS: usize = 32;

fn buffer_pool() -> &'static Mutex<Vec<Vec<u8>>> {
    static POOL: OnceLock<Mutex<Vec<Vec<u8>>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(Vec::with_capacity(MAX_POOLED_BUFFERS)))
}

fn take_buffer(capacity: usize) -> Vec<u8> {
    if let Some(mut buf) = buffer_pool()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pop()
    {
        buf.clear();
        if buf.capacity() < capacity {
            buf.reserve(capacity - buf.capacity());
        }
        return buf;
    }
    Vec::with_capacity(capacity)
}

fn return_buffer(mut buf: Vec<u8>) {
    if buf.capacity() < MIN_BUFFER_BYTES || buf.capacity() > MAX_BUFFER_BYTES {
        return;
    }
    buf.clear();
    let mut pool = buffer_pool().lock().unwrap_or_else(|e| e.into_inner());
    if pool.len() < MAX_POOLED_BUFFERS {
        pool.push(buf);
    }
}

#[cfg(windows)]
fn write_all_at(file: &File, mut offset: u64, mut bytes: &[u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !bytes.is_empty() {
        let written = file.seek_write(bytes, offset)?;
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write whole buffer",
            ));
        }
        offset = offset.saturating_add(written as u64);
        bytes = &bytes[written..];
    }
    Ok(())
}

/// Collapses concurrent `sync_data` calls across workers sharing one staging file
/// so N overlapping checkpoints issue 1–2 OS flush barriers instead of N.
#[derive(Default)]
pub(super) struct SyncCoalescer {
    requested: AtomicU64,
    synced: AtomicU64,
    lock: tokio::sync::Mutex<()>,
}

impl SyncCoalescer {
    pub(super) async fn sync(&self, file: File) -> io::Result<()> {
        let ticket = self.requested.fetch_add(1, Ordering::AcqRel) + 1;
        if self.synced.load(Ordering::Acquire) >= ticket {
            return Ok(());
        }
        let _guard = self.lock.lock().await;
        if self.synced.load(Ordering::Acquire) >= ticket {
            return Ok(());
        }
        let batch = self.requested.load(Ordering::Acquire);
        let result = tokio::task::spawn_blocking(move || file.sync_data())
            .await
            .map_err(io::Error::other)?;
        if result.is_ok() {
            self.synced.store(batch, Ordering::Release);
        }
        result
    }
}

pub(super) struct WriterSnapshot {
    pub(super) written: u64,
    pub(super) hash: Option<Sha256>,
    pub(super) file: File,
}

enum Cmd {
    Write(Vec<u8>),
    Checkpoint(oneshot::Sender<io::Result<File>>),
    Finish(oneshot::Sender<io::Result<File>>),
}

pub(super) struct SegmentWriter {
    buffer_cap: usize,
    current: Vec<u8>,
    hash: Option<Sha256>,
    cmd_tx: Option<mpsc::SyncSender<Cmd>>,
    free_rx: async_mpsc::Receiver<Vec<u8>>,
    worker: Option<JoinHandle<()>>,
    written: u64,
    failed: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<(io::ErrorKind, String)>>>,
}

impl SegmentWriter {
    pub(super) fn open(
        path: &Path,
        shared: bool,
        offset: u64,
        existing: u64,
        buffer_bytes: usize,
        hash: Option<Sha256>,
    ) -> io::Result<Self> {
        Self::open_with_exclusive(path, shared, offset, existing, buffer_bytes, hash, None)
    }

    pub(super) fn open_with_exclusive(
        path: &Path,
        shared: bool,
        offset: u64,
        existing: u64,
        buffer_bytes: usize,
        hash: Option<Sha256>,
        exclusive_stage: Option<Arc<File>>,
    ) -> io::Result<Self> {
        let buffer_cap = buffer_bytes.clamp(MIN_BUFFER_BYTES, MAX_BUFFER_BYTES);
        let positioned_handle = if cfg!(windows) && shared {
            exclusive_stage
        } else {
            None
        };
        let mut sequential_file = if positioned_handle.is_none() {
            let mut options = OpenOptions::new();
            options
                .create(!shared)
                .write(true)
                .truncate(!shared && existing == 0);
            let mut file = options.open(path)?;
            if shared {
                file.seek(SeekFrom::Start(offset))?;
            } else if existing > 0 {
                file.set_len(existing)?;
                file.seek(SeekFrom::Start(existing))?;
            }
            Some(file)
        } else {
            None
        };
        // Bounded to in-flight buffers plus Checkpoint/Finish so send never blocks Tokio.
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<Cmd>(PIPELINE_BUFFERS + 2);
        let (free_tx, free_rx) = async_mpsc::channel::<Vec<u8>>(PIPELINE_BUFFERS);
        for _ in 0..PIPELINE_BUFFERS - 1 {
            let _ = free_tx.try_send(take_buffer(buffer_cap));
        }
        let failed = Arc::new(AtomicBool::new(false));
        let last_error: Arc<Mutex<Option<(io::ErrorKind, String)>>> = Arc::new(Mutex::new(None));
        let worker_failed = failed.clone();
        let worker_error = last_error.clone();
        let current = take_buffer(buffer_cap);
        let mut write_offset = offset;
        let worker = std::thread::Builder::new()
            .name("segment-writer".into())
            .spawn(move || {
                let mut latched: Option<(io::ErrorKind, String)> = None;
                let clone_err = |err: &Option<(io::ErrorKind, String)>| -> io::Error {
                    let (kind, msg) = err.as_ref().unwrap();
                    io::Error::new(*kind, msg.clone())
                };
                let clone_file =
                    |seq: &Option<File>, pos: &Option<Arc<File>>| -> io::Result<File> {
                        if let Some(file) = seq {
                            file.try_clone()
                        } else {
                            pos.as_ref().unwrap().try_clone()
                        }
                    };
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        Cmd::Write(mut buf) => {
                            if latched.is_none() && !buf.is_empty() {
                                let write_res = if let Some(file) = &mut sequential_file {
                                    file.write_all(&buf)
                                } else {
                                    #[cfg(windows)]
                                    {
                                        let res = write_all_at(
                                            positioned_handle.as_ref().unwrap(),
                                            write_offset,
                                            &buf,
                                        );
                                        if res.is_ok() {
                                            write_offset =
                                                write_offset.saturating_add(buf.len() as u64);
                                        }
                                        res
                                    }
                                    #[cfg(not(windows))]
                                    {
                                        let _ = &mut write_offset;
                                        Err(io::Error::other("Positioned handle unavailable"))
                                    }
                                };
                                if let Err(error) = write_res {
                                    let entry = (error.kind(), error.to_string());
                                    *worker_error.lock().unwrap_or_else(|e| e.into_inner()) =
                                        Some(entry.clone());
                                    worker_failed.store(true, Ordering::Release);
                                    latched = Some(entry);
                                }
                            }
                            buf.clear();
                            if let Err(
                                async_mpsc::error::TrySendError::Full(returned)
                                | async_mpsc::error::TrySendError::Closed(returned),
                            ) = free_tx.try_send(buf)
                            {
                                return_buffer(returned);
                            }
                        }
                        Cmd::Checkpoint(reply) => {
                            let res = if latched.is_some() {
                                Err(clone_err(&latched))
                            } else {
                                clone_file(&sequential_file, &positioned_handle)
                            };
                            let _ = reply.send(res);
                        }
                        Cmd::Finish(reply) => {
                            let res = if latched.is_some() {
                                Err(clone_err(&latched))
                            } else {
                                clone_file(&sequential_file, &positioned_handle)
                            };
                            let _ = reply.send(res);
                            return;
                        }
                    }
                }
            })?;
        Ok(Self {
            buffer_cap,
            current,
            hash,
            cmd_tx: Some(cmd_tx),
            free_rx,
            worker: Some(worker),
            written: existing,
            failed,
            last_error,
        })
    }

    fn check_error(&self) -> io::Result<()> {
        if self.failed.load(Ordering::Acquire) {
            if let Some((kind, msg)) = self
                .last_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                return Err(io::Error::new(*kind, msg.clone()));
            }
            return Err(io::Error::other("Segment writer failed"));
        }
        Ok(())
    }

    pub(super) async fn write_all(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        self.check_error()?;
        // Hash the whole incoming chunk in one pass while hot in L1 cache on the active core.
        if let Some(hash) = &mut self.hash {
            hash.update(bytes);
        }
        while !bytes.is_empty() {
            let room = self.buffer_cap.saturating_sub(self.current.len());
            if room == 0 {
                self.flush_buffer().await?;
                continue;
            }
            let take = room.min(bytes.len());
            self.current.extend_from_slice(&bytes[..take]);
            self.written = self.written.saturating_add(take as u64);
            bytes = &bytes[take..];
            if self.current.len() >= self.buffer_cap {
                self.flush_buffer().await?;
            }
        }
        Ok(())
    }

    async fn flush_buffer(&mut self) -> io::Result<()> {
        if self.current.is_empty() {
            return Ok(());
        }
        self.check_error()?;
        let next = match self.free_rx.try_recv() {
            Ok(buf) => buf,
            Err(async_mpsc::error::TryRecvError::Empty) => self
                .free_rx
                .recv()
                .await
                .ok_or_else(|| io::Error::other("Segment writer stopped unexpectedly"))?,
            Err(async_mpsc::error::TryRecvError::Disconnected) => {
                return Err(io::Error::other("Segment writer stopped unexpectedly"));
            }
        };
        self.check_error()?;
        let full = std::mem::replace(&mut self.current, next);
        let tx = self
            .cmd_tx
            .as_ref()
            .ok_or_else(|| io::Error::other("Segment writer already closed"))?;
        tx.send(Cmd::Write(full))
            .map_err(|_| io::Error::other("Segment writer stopped unexpectedly"))
    }

    /// Flushes queued bytes to the OS file handle and returns a consistent
    /// `(written, hash_state, cloned_file)` snapshot without closing the writer.
    pub(super) async fn checkpoint(&mut self) -> io::Result<WriterSnapshot> {
        self.flush_buffer().await?;
        let (reply_tx, reply_rx) = oneshot::channel();
        let tx = self
            .cmd_tx
            .as_ref()
            .ok_or_else(|| io::Error::other("Segment writer already closed"))?;
        tx.send(Cmd::Checkpoint(reply_tx))
            .map_err(|_| io::Error::other("Segment writer stopped unexpectedly"))?;
        let file = reply_rx
            .await
            .map_err(|_| io::Error::other("Segment writer stopped before checkpoint"))??;
        Ok(WriterSnapshot {
            written: self.written,
            hash: self.hash.clone(),
            file,
        })
    }

    /// Flushes all pending bytes, stops the worker thread, and returns the
    /// exact final byte count, live SHA-256 state, and underlying file handle.
    pub(super) async fn finish(mut self) -> io::Result<WriterSnapshot> {
        let flush = self.flush_buffer().await;
        let (reply_tx, reply_rx) = oneshot::channel();
        let send_ok = if let Some(tx) = self.cmd_tx.take() {
            tx.send(Cmd::Finish(reply_tx)).is_ok()
        } else {
            false
        };
        if let Some(worker) = self.worker.take() {
            let _ = tokio::task::spawn_blocking(move || worker.join()).await;
        }
        flush?;
        if !send_ok {
            return Err(io::Error::other("Segment writer stopped unexpectedly"));
        }
        let file = reply_rx
            .await
            .map_err(|_| io::Error::other("Segment writer stopped before finish"))??;
        Ok(WriterSnapshot {
            written: self.written,
            hash: self.hash.take(),
            file,
        })
    }
}

impl Drop for SegmentWriter {
    fn drop(&mut self) {
        self.cmd_tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        return_buffer(std::mem::take(&mut self.current));
        while let Ok(buf) = self.free_rx.try_recv() {
            return_buffer(buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    async fn segment_writer_matches_full_sha256_across_multiple_buffers_and_checkpoints() {
        let path = std::env::temp_dir().join(format!("writer-test-{}", uuid::Uuid::new_v4()));
        let mut writer =
            SegmentWriter::open(&path, false, 0, 0, MIN_BUFFER_BYTES, Some(Sha256::new())).unwrap();
        let first = vec![0x31u8; MIN_BUFFER_BYTES + 123];
        let second = vec![0x7au8; 2 * MIN_BUFFER_BYTES + 45];
        writer.write_all(&first).await.unwrap();
        let snap = writer.checkpoint().await.unwrap();
        assert_eq!(snap.written, first.len() as u64);
        assert_eq!(
            format!("{:x}", snap.hash.unwrap().finalize()),
            format!("{:x}", Sha256::digest(&first))
        );
        writer.write_all(&second).await.unwrap();
        let done = writer.finish().await.unwrap();
        assert_eq!(done.written, (first.len() + second.len()) as u64);
        let mut expected = Sha256::new();
        expected.update(&first);
        expected.update(&second);
        assert_eq!(
            format!("{:x}", done.hash.unwrap().finalize()),
            format!("{:x}", expected.finalize())
        );
        assert_eq!(std::fs::metadata(&path).unwrap().len(), done.written);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn segment_writer_honors_shared_offset_and_existing_prefix() {
        let path = std::env::temp_dir().join(format!("writer-shared-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, vec![0u8; 4096]).unwrap();
        let prefix = b"hello ";
        let mut initial = Sha256::new();
        initial.update(prefix);
        let mut writer = SegmentWriter::open(
            &path,
            true,
            100 + prefix.len() as u64,
            prefix.len() as u64,
            MIN_BUFFER_BYTES,
            Some(initial),
        )
        .unwrap();
        writer.write_all(b"world!").await.unwrap();
        let done = writer.finish().await.unwrap();
        assert_eq!(done.written, 12);
        assert_eq!(
            format!("{:x}", done.hash.unwrap().finalize()),
            format!("{:x}", Sha256::digest(b"hello world!"))
        );
        let saved = std::fs::read(&path).unwrap();
        assert_eq!(&saved[106..112], b"world!");
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn sync_coalescer_batches_overlapping_waiters_and_preserves_order() {
        let path = std::env::temp_dir().join(format!("coalescer-{}", uuid::Uuid::new_v4()));
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .read(true)
            .open(&path)
            .unwrap();
        let coalescer = Arc::new(SyncCoalescer::default());
        let ok = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let coalescer = coalescer.clone();
            let file = file.try_clone().unwrap();
            let ok = ok.clone();
            tasks.push(tokio::spawn(async move {
                coalescer.sync(file).await.unwrap();
                ok.fetch_add(1, Ordering::Relaxed);
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(ok.load(Ordering::Relaxed), 8);
        assert_eq!(coalescer.synced.load(Ordering::Acquire), 8);
        drop(file);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn segment_writer_surfaces_write_error_before_finish() {
        let path = std::env::temp_dir().join(format!("writer-err-{}", uuid::Uuid::new_v4()));
        let mut writer = SegmentWriter::open(&path, false, 0, 0, MIN_BUFFER_BYTES, None).unwrap();
        writer.failed.store(true, Ordering::Release);
        *writer.last_error.lock().unwrap() = Some((io::ErrorKind::StorageFull, "disk full".into()));
        let err = writer.write_all(b"more bytes").await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(err.to_string(), "disk full");
        drop(writer);
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn exclusive_positioned_writer_blocks_external_writes_and_preserves_bytes() {
        use std::os::windows::fs::OpenOptionsExt;
        let path = std::env::temp_dir().join(format!("writer-excl-{}", uuid::Uuid::new_v4()));
        let handle = Arc::new(
            OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .share_mode(0x0000_0001)
                .open(&path)
                .unwrap(),
        );
        handle.set_len(2048).unwrap();
        assert!(
            OpenOptions::new().write(true).open(&path).is_err(),
            "External write open must fail with sharing violation while exclusive handle is held"
        );
        let mut w1 = SegmentWriter::open_with_exclusive(
            &path,
            true,
            0,
            0,
            MIN_BUFFER_BYTES,
            Some(Sha256::new()),
            Some(handle.clone()),
        )
        .unwrap();
        let mut w2 = SegmentWriter::open_with_exclusive(
            &path,
            true,
            1024,
            0,
            MIN_BUFFER_BYTES,
            Some(Sha256::new()),
            Some(handle.clone()),
        )
        .unwrap();
        let (mut r1, mut r2) = tokio::join!(
            async {
                w1.write_all(&vec![0xaa; 1024]).await.unwrap();
                w1.finish().await.unwrap()
            },
            async {
                w2.write_all(&vec![0x55; 1024]).await.unwrap();
                w2.finish().await.unwrap()
            }
        );
        assert_eq!(
            format!("{:x}", r1.hash.take().unwrap().finalize()),
            format!("{:x}", Sha256::digest(vec![0xaa; 1024]))
        );
        assert_eq!(
            format!("{:x}", r2.hash.take().unwrap().finalize()),
            format!("{:x}", Sha256::digest(vec![0x55; 1024]))
        );
        drop(r1);
        drop(r2);
        drop(handle);
        let content = std::fs::read(&path).unwrap();
        assert!(content[..1024].iter().all(|&b| b == 0xaa));
        assert!(content[1024..].iter().all(|&b| b == 0x55));
        std::fs::remove_file(path).unwrap();
    }
}
