//! A browser capture waiting for its prompt keeps its verified response open,
//! so a single-use link is never requested twice. That open response holds an
//! origin permit and a global transfer permit. Waiting captures may hold at
//! most a quarter of either budget, rounded up, and never an origin's last
//! permit, so a prompt never stalls that site's other downloads (at one request
//! per site no prompt waits). A prompt never gives its response up. Instead a
//! capture reserves its place before the browser pauses its download and
//! before the app's verification GET; one beyond the caps is refused there, so
//! the file stays in the browser untouched. Page-batch items waiting to start
//! release their oldest responses instead, and request the file again when
//! they start.
use super::*;
use std::collections::VecDeque;
use std::sync::Weak;

const GLOBAL_PINS: usize = GLOBAL_REQUESTS / 4;
/// How long a place reserved by the extension waits for its capture to arrive.
pub(super) const RESERVATION_TTL: Duration = Duration::from_secs(15);

fn origin_pins(origin_limit: usize) -> usize {
    origin_limit.div_ceil(4).min(origin_limit.saturating_sub(1))
}

struct Pin {
    origin: String,
    task: Weak<DownloadTask>,
    prompt: bool,
}

/// A place kept for a prompt between its reservation and its pin.
struct Reservation {
    origin: String,
    /// The extension's reservation expires; the app's lasts until its pin.
    expires: Option<std::time::Instant>,
}

#[derive(Default)]
pub(super) struct PromptPins {
    pins: tokio::sync::Mutex<VecDeque<Pin>>,
    reserved: std::sync::Mutex<HashMap<String, Reservation>>,
}

impl PromptPins {
    /// Keeps a place for the prompt `key` from `origin`, counted like a waiting
    /// prompt. False when the caps are full. Reserving under a key that holds
    /// a place keeps it, with the new expiry.
    pub(super) async fn reserve(
        &self,
        key: &str,
        origin: &str,
        origin_limit: usize,
        expires: Option<std::time::Instant>,
    ) -> bool {
        let pins = self.pins.lock().await;
        let mut waiting = Vec::new();
        for pin in pins.iter().filter(|pin| pin.prompt) {
            if let Some(task) = pin.task.upgrade() {
                if Self::waiting(&task).await {
                    waiting.push(pin.origin.as_str());
                }
            }
        }
        let mut reserved = self.live_reservations();
        if let Some(place) = reserved.get_mut(key).filter(|place| place.origin == origin) {
            place.expires = expires;
            return true;
        }
        let held = waiting.into_iter().chain(
            reserved
                .iter()
                .filter(|(other, _)| other.as_str() != key)
                .map(|(_, place)| place.origin.as_str()),
        );
        let (mut here, mut total) = (0, 0);
        for held in held {
            here += usize::from(held == origin);
            total += 1;
        }
        let room = here < origin_pins(origin_limit) && total < GLOBAL_PINS;
        if room {
            reserved.insert(
                key.to_owned(),
                Reservation {
                    origin: origin.to_owned(),
                    expires,
                },
            );
        }
        room
    }

    pub(super) fn release(&self, key: &str) {
        self.reserved.lock().unwrap().remove(key);
    }

    fn live_reservations(&self) -> std::sync::MutexGuard<'_, HashMap<String, Reservation>> {
        let mut reserved = self.reserved.lock().unwrap();
        let now = std::time::Instant::now();
        reserved.retain(|_, place| place.expires.is_none_or(|at| at > now));
        reserved
    }

    /// Registers a task whose verified response from `origin` was just pinned,
    /// using the place `reservation` kept for it. Returns false when it is a
    /// prompt beyond the caps; the caller refuses it.
    pub(super) async fn pin(
        &self,
        task: &Arc<DownloadTask>,
        origin: String,
        origin_limit: usize,
        prompt: bool,
        reservation: Option<&str>,
    ) -> bool {
        let mut pins = self.pins.lock().await;
        // Oldest first. Started, cancelled and removed downloads no longer
        // hold a pinned response.
        let mut waiting = Vec::new();
        for pin in pins.drain(..) {
            if let Some(task) = pin.task.upgrade() {
                if Self::waiting(&task).await {
                    waiting.push((pin, task));
                }
            }
        }
        let new = waiting.len();
        waiting.push((
            Pin {
                origin,
                task: Arc::downgrade(task),
                prompt,
            },
            task.clone(),
        ));
        // Other captures' places count as waiting prompts; this one's is used now.
        let (reserved, others) = {
            let mut places = self.live_reservations();
            // A place counts only for the site it was kept for: a redirect hands
            // the response, and its permit, to the site that answered.
            let reserved = reservation
                .and_then(|key| places.remove(key))
                .is_some_and(|place| place.origin == waiting[new].0.origin);
            let others = places
                .values()
                .map(|place| place.origin.clone())
                .collect::<Vec<_>>();
            (reserved, others)
        };

        // Prompts keep their place, oldest first; only a new one without a
        // reserved place must fit. Batch items fill the remaining room, newest first.
        let cap = origin_pins(origin_limit);
        let mut per_origin = HashMap::<&str, usize>::new();
        let mut total = others.len();
        for origin in &others {
            *per_origin.entry(origin).or_default() += 1;
        }
        let mut kept = vec![false; waiting.len()];
        let order = (0..waiting.len())
            .filter(|&i| waiting[i].0.prompt)
            .chain((0..waiting.len()).rev().filter(|&i| !waiting[i].0.prompt));
        for i in order {
            let count = per_origin.entry(waiting[i].0.origin.as_str()).or_default();
            if (*count < cap && total < GLOBAL_PINS)
                || (waiting[i].0.prompt && (i != new || reserved))
            {
                *count += 1;
                total += 1;
                kept[i] = true;
            }
        }
        for (i, (pin, task)) in waiting.into_iter().enumerate() {
            if kept[i] {
                pins.push_back(pin);
            } else if !pin.prompt {
                Self::release_response(&task).await;
            }
        }
        kept[new] || !prompt
    }

    async fn waiting(task: &DownloadTask) -> bool {
        !task.record.read().await.status.is_active() && task.prefetched.lock().unwrap().is_some()
    }

    async fn release_response(task: &DownloadTask) {
        // Holding the record lock: once the dispatcher marks the task active,
        // its run owns the response.
        let record = task.record.read().await;
        if !record.status.is_active() {
            drop(task.prefetched.lock().unwrap().take());
        }
    }
}
