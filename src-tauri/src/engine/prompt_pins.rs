//! A browser capture waiting for its prompt keeps its verified response open,
//! so a single-use link is never requested twice. That open response holds an
//! origin permit and a global transfer permit. Waiting prompts may hold at
//! most a quarter of either budget, rounded up, and never an origin's last
//! permit. The oldest are released first; a released capture starts with a
//! new request once its prompt is confirmed.
use super::*;
use std::collections::VecDeque;
use std::sync::Weak;

const GLOBAL_PINS: usize = GLOBAL_REQUESTS / 4;

fn origin_pins(origin_limit: usize) -> usize {
    origin_limit.div_ceil(4).min(origin_limit.saturating_sub(1))
}

#[derive(Default)]
pub(super) struct PromptPins(tokio::sync::Mutex<VecDeque<(String, Weak<DownloadTask>)>>);

impl PromptPins {
    /// Registers a task whose verified response from `origin` was just pinned,
    /// then releases the oldest waiting responses beyond the caps.
    pub(super) async fn pin(&self, task: &Arc<DownloadTask>, origin: String, origin_limit: usize) {
        let mut pins = self.0.lock().await;
        pins.push_back((origin, Arc::downgrade(task)));
        // Started, cancelled and removed downloads no longer hold a pinned response.
        let mut waiting = Vec::new();
        for (origin, task) in pins.drain(..) {
            if let Some(task) = task.upgrade() {
                if Self::waiting(&task).await {
                    waiting.push((origin, task));
                }
            }
        }
        let per_origin_cap = origin_pins(origin_limit);
        let mut per_origin = HashMap::<String, usize>::new();
        for (origin, task) in waiting.into_iter().rev() {
            let count = per_origin.entry(origin.clone()).or_default();
            if *count < per_origin_cap && pins.len() < GLOBAL_PINS {
                *count += 1;
                pins.push_front((origin, Arc::downgrade(&task)));
            } else {
                Self::release(&task).await;
            }
        }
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
