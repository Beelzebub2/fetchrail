//! "Start, then grow": the first response of a run keeps streaming as worker 0
//! while range workers ask for the rest of the file. A valid 206 proves the
//! split and worker 0 stops at its boundary. A refusal, or no evidence by the
//! time worker 0 reaches its boundary, leaves worker 0 to finish the file alone,
//! so a single-use or range-refusing source still completes on its first response.
use super::*;
use std::sync::atomic::AtomicU8;
use tokio::sync::Notify;

/// How long the first stream pauses at its boundary for range evidence.
const BOUNDARY_WAIT: Duration = Duration::from_secs(3);
const UNKNOWN: u8 = 0;
const PROVEN: u8 = 1;
const REFUSED: u8 = 2;

/// The first response, kept open as worker 0. `offset` is the next
/// representation byte its body yields; `leftover` was read past a boundary.
pub(super) struct Primary {
    pub(super) response: FirstResponse,
    pub(super) offset: u64,
    pub(super) leftover: Vec<u8>,
    /// A 206 to `bytes=0-` already proved ranges; a browser's 200 did not.
    pub(super) proven: bool,
}

impl Primary {
    pub(super) fn new(response: VerifiedResponse, proven: bool) -> Self {
        Self {
            response: FirstResponse::Ready(response),
            offset: 0,
            leftover: Vec::new(),
            proven,
        }
    }

    /// A first GET still waiting for its headers; a HEAD described the file.
    pub(super) fn pending(first: FirstGet) -> Self {
        Self {
            response: FirstResponse::Pending(first),
            offset: 0,
            leftover: Vec::new(),
            proven: false,
        }
    }
}

pub(super) enum FirstResponse {
    Ready(VerifiedResponse),
    Pending(FirstGet),
}

type FirstAnswer = EngineResult<(ProbeResult, Option<Primary>)>;

/// A manual start's first GET, running on its own. Dropped, it stops waiting.
pub(super) struct FirstGet(tokio::task::JoinHandle<FirstAnswer>);

impl FirstGet {
    pub(super) fn spawn(
        get: impl std::future::Future<Output = FirstAnswer> + Send + 'static,
    ) -> Self {
        Self(tokio::spawn(get))
    }

    /// Worker 0 waits for the GET. Its answer is used only if it comes from
    /// the URL, length and validator the HEAD planned the ranges with; None
    /// tells worker 0 to request its range like any other worker.
    pub(super) async fn arrive(
        mut self,
        planned: &ProbeResult,
        cancel: &CancellationToken,
    ) -> EngineResult<Option<(VerifiedResponse, Vec<u8>, bool)>> {
        let answer = tokio::select! {
            answer = &mut self => answer,
            _ = cancel.cancelled() => return Err(EngineError::Cancelled),
        };
        Ok(match answer {
            Ok((
                probe,
                Some(Primary {
                    response: FirstResponse::Ready(response),
                    leftover,
                    proven,
                    ..
                }),
            )) if probe.final_url == planned.final_url
                && probe.total_bytes == planned.total_bytes
                && probe.validator == planned.validator =>
            {
                Some((response, leftover, proven))
            }
            Err(EngineError::Cancelled) => return Err(EngineError::Cancelled),
            _ => None,
        })
    }
}

impl std::future::Future for FirstGet {
    type Output = FirstAnswer;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<FirstAnswer> {
        std::pin::Pin::new(&mut self.0).poll(context).map(|joined| {
            joined.unwrap_or_else(|error| Err(EngineError::Message(error.to_string())))
        })
    }
}

impl Drop for FirstGet {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) struct Growth {
    state: AtomicU8,
    changed: Notify,
    /// Cancelled on refusal, so range workers waiting for admission stand down unsent.
    standdown: CancellationToken,
}

impl Growth {
    pub(super) fn new(proven: bool, batch: &CancellationToken) -> Self {
        Self {
            state: AtomicU8::new(if proven { PROVEN } else { UNKNOWN }),
            changed: Notify::new(),
            standdown: batch.child_token(),
        }
    }

    /// Record a valid 206. False once worker 0 has taken the rest of the file.
    pub(super) fn prove(&self) -> bool {
        self.settle(PROVEN)
    }

    /// Record a range refusal. False if a 206 already proved ranges.
    pub(super) fn refuse(&self) -> bool {
        let refused = self.settle(REFUSED);
        if refused {
            self.standdown.cancel();
        }
        refused
    }

    pub(super) fn proven(&self) -> bool {
        self.state.load(Ordering::Acquire) == PROVEN
    }

    pub(super) fn refused(&self) -> bool {
        self.state.load(Ordering::Acquire) == REFUSED
    }

    /// Range workers stand down on refusal; worker 0 only stops with the batch.
    pub(super) fn cancel_for<'a>(
        &'a self,
        primary: bool,
        batch: &'a CancellationToken,
    ) -> &'a CancellationToken {
        if primary {
            batch
        } else {
            &self.standdown
        }
    }

    fn settle(&self, outcome: u8) -> bool {
        let state = self
            .state
            .compare_exchange(UNKNOWN, outcome, Ordering::AcqRel, Ordering::Acquire)
            .map_or_else(|current| current, |_| outcome);
        self.changed.notify_waiters();
        state == outcome
    }

    /// After worker 0 finishes range `index` with its stream parked at the
    /// boundary: the range it continues into, or None to stop there.
    pub(super) async fn continue_after(
        &self,
        index: usize,
        next_range: &AtomicUsize,
        count: usize,
        cancel: &CancellationToken,
    ) -> Option<usize> {
        let next = index + 1;
        if next >= count {
            return None;
        }
        let deadline = tokio::time::Instant::now() + BOUNDARY_WAIT;
        loop {
            // Registered before the check, so a settle in between still wakes us.
            let changed = self.changed.notified();
            match self.state.load(Ordering::Acquire) {
                // Keep streaming only into work nobody has claimed yet.
                PROVEN => {
                    return next_range
                        .compare_exchange(next, next + 1, Ordering::AcqRel, Ordering::Acquire)
                        .ok()
                        .map(|_| next)
                }
                // Range workers stood down before writing; the rest is worker 0's.
                REFUSED => {
                    next_range.fetch_max(count, Ordering::AcqRel);
                    return Some(next);
                }
                _ => {}
            }
            tokio::select! {
                _ = changed => {}
                _ = tokio::time::sleep_until(deadline) => { self.refuse(); }
                _ = cancel.cancelled() => return None,
            }
        }
    }
}
