//! A browser capture waiting for its prompt keeps its verified response open,
//! so a single-use link is never requested twice. That open response holds an
//! origin permit and a global transfer permit. Waiting captures may hold at
//! most a quarter of either budget, rounded up, and never an origin's last
//! permit. A prompt never gives its response up: one beyond the caps is
//! refused before the browser cancels its download, so the file stays in the
//! browser. Page-batch items waiting to start release their oldest responses
//! instead, and request the file again when they start.
use super::*;
use std::collections::VecDeque;
use std::sync::Weak;

const GLOBAL_PINS: usize = GLOBAL_REQUESTS / 4;

fn origin_pins(origin_limit: usize) -> usize {
    origin_limit.div_ceil(4).min(origin_limit.saturating_sub(1))
}

struct Pin {
    origin: String,
    task: Weak<DownloadTask>,
    prompt: bool,
}

#[derive(Default)]
pub(super) struct PromptPins(tokio::sync::Mutex<VecDeque<Pin>>);

impl PromptPins {
    /// Registers a task whose verified response from `origin` was just pinned.
    /// Returns false when it is a prompt beyond the caps; the caller refuses it.
    pub(super) async fn pin(
        &self,
        task: &Arc<DownloadTask>,
        origin: String,
        origin_limit: usize,
        prompt: bool,
    ) -> bool {
        let mut pins = self.0.lock().await;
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

        // Prompts keep their place, oldest first; only a new one must fit.
        // Batch items fill the remaining room, newest first.
        let cap = origin_pins(origin_limit);
        let mut per_origin = HashMap::<&str, usize>::new();
        let mut kept = vec![false; waiting.len()];
        let mut total = 0;
        let order = (0..waiting.len())
            .filter(|&i| waiting[i].0.prompt)
            .chain((0..waiting.len()).rev().filter(|&i| !waiting[i].0.prompt));
        for i in order {
            let count = per_origin.entry(waiting[i].0.origin.as_str()).or_default();
            if (*count < cap && total < GLOBAL_PINS) || (waiting[i].0.prompt && i != new) {
                *count += 1;
                total += 1;
                kept[i] = true;
            }
        }
        for (i, (pin, task)) in waiting.into_iter().enumerate() {
            if kept[i] {
                pins.push_back(pin);
            } else if !pin.prompt {
                Self::release(&task).await;
            }
        }
        kept[new] || !prompt
    }

    async fn waiting(task: &DownloadTask) -> bool {
        !task.record.read().await.status.is_active() && task.prefetched.lock().unwrap().is_some()
    }

    async fn release(task: &DownloadTask) {
        // Holding the record lock: once the dispatcher marks the task active,
        // its run owns the response.
        let record = task.record.read().await;
        if !record.status.is_active() {
            drop(task.prefetched.lock().unwrap().take());
        }
    }
}
