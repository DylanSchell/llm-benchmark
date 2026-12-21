//! BenchmarkQueue - mirrors Java BenchmarkQueue.java
//! Thread-safe concurrent queue for benchmark items.

use crate::models::queue_item::{BenchmarkQueueItem, QueueItemStatus};
use benchmark_types::util::recover_poisoned;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

/// Internal state, protected by a single Mutex to ensure atomic transitions.
#[derive(Debug)]
struct InnerQueue {
    inner: VecDeque<BenchmarkQueueItem>,
    all_items: Vec<BenchmarkQueueItem>,
    current_items: HashMap<String, BenchmarkQueueItem>,
}

/// A concurrent queue for benchmark queue items.
/// All state is guarded by a single Mutex so that add/poll/complete/fail are
/// atomic and readers always observe a consistent view.
#[derive(Debug)]
pub struct BenchmarkQueue {
    data: Arc<Mutex<InnerQueue>>,
    /// Notified whenever items are added to the queue.
    notifier: Arc<Notify>,
}

impl Clone for BenchmarkQueue {
    fn clone(&self) -> Self {
        Self {
            data: Arc::clone(&self.data),
            notifier: Arc::clone(&self.notifier),
        }
    }
}

impl BenchmarkQueue {
    /// Create a new empty queue.
    pub fn new() -> Self {
        Self {
            data: Arc::new(Mutex::new(InnerQueue {
                inner: VecDeque::new(),
                all_items: Vec::new(),
                current_items: HashMap::new(),
            })),
            notifier: Arc::new(Notify::new()),
        }
    }

    /// Add a single item to the queue.
    pub fn add(&self, item: BenchmarkQueueItem) {
        let mut data = recover_poisoned(self.data.lock());
        data.inner.push_back(item.clone());
        data.all_items.push(item);
        drop(data);
        // Wake the queue worker so it picks up the new item
        self.notifier.notify_waiters();
    }

    /// Add multiple items to the queue.
    pub fn add_all(&self, items: Vec<BenchmarkQueueItem>) {
        let mut data = recover_poisoned(self.data.lock());
        for item in items {
            data.inner.push_back(item.clone());
            data.all_items.push(item);
        }
        // Wake the queue worker — items are available
        self.notifier.notify_waiters();
    }

    /// Poll the next item from the queue (removes it).
    pub fn poll_next(&self) -> Option<BenchmarkQueueItem> {
        let mut data = recover_poisoned(self.data.lock());
        if let Some(mut item) = data.inner.pop_front() {
            Self::mark_running(&mut data, &mut item);
            Some(item)
        } else {
            None
        }
    }

    /// Poll the next item the global worker lane may run: every pending item
    /// except the QA items carrying a per-run concurrency override (both
    /// `mmlu_parallelism` and `mmlu_batch_id` set — the frozen field names
    /// are the QA run parameters). Override items are dispatched by the
    /// processor's QA lane under a batch-scoped semaphore, so the global lane
    /// must not consume them; an override item missing its batch id falls
    /// back to the global lane (it cannot key a batch semaphore).
    pub fn poll_next_global(&self) -> Option<BenchmarkQueueItem> {
        let mut data = recover_poisoned(self.data.lock());
        let pos = data.inner.iter().position(|item| !item.is_qa_override())?;
        let mut item = data.inner.remove(pos).expect("position found above");
        Self::mark_running(&mut data, &mut item);
        Some(item)
    }

    /// Poll one specific pending item by id (removes it from the pending queue
    /// and marks it RUNNING). Returns `None` when no pending item carries the
    /// id — e.g. it was cancelled or already dispatched between a peek and
    /// this call.
    pub fn poll_by_id(&self, item_id: &str) -> Option<BenchmarkQueueItem> {
        let mut data = recover_poisoned(self.data.lock());
        let pos = data.inner.iter().position(|item| item.id == item_id)?;
        let mut item = data.inner.remove(pos).expect("position found above");
        Self::mark_running(&mut data, &mut item);
        Some(item)
    }

    /// The pending QA items carrying a concurrency override, in queue order:
    /// `(item id, batch id, permits)`. Exactly the items
    /// [`Self::poll_next_global`] skips — the two lanes are complementary.
    pub fn pending_qa_overrides(&self) -> Vec<(String, String, u8)> {
        let data = recover_poisoned(self.data.lock());
        data.inner
            .iter()
            .filter_map(|item| {
                if !item.is_qa_override() {
                    return None;
                }
                Some((
                    item.id.clone(),
                    item.mmlu_batch_id
                        .clone()
                        .expect("override implies batch id"),
                    item.mmlu_parallelism.expect("override implies permits"),
                ))
            })
            .collect()
    }

    /// The MMLU-era name of [`Self::pending_qa_overrides`]: identical
    /// behavior (every override item today is MMLU), kept for the call sites
    /// and the tests that predate the QA generalization. New code uses
    /// [`Self::pending_qa_overrides`].
    pub fn pending_mmlu_overrides(&self) -> Vec<(String, String, u8)> {
        self.pending_qa_overrides()
    }

    /// Mark a just-polled item RUNNING in all three views (`all_items` and
    /// `current_items` included). The caller holds the lock and has already
    /// removed the item from `inner`.
    fn mark_running(data: &mut InnerQueue, item: &mut BenchmarkQueueItem) {
        item.status = QueueItemStatus::RUNNING;
        // Update all_items so get_all_items() reflects RUNNING status
        for existing in data.all_items.iter_mut() {
            if existing.id == item.id {
                *existing = item.clone();
                break;
            }
        }
        // Track the item by ID so multiple parallel workers can coexist
        data.current_items.insert(item.id.clone(), item.clone());
    }

    /// Complete a specific item by ID (matches Java completeCurrent).
    pub fn complete_current(&self, item_id: &str) -> bool {
        let mut data = recover_poisoned(self.data.lock());
        if data.current_items.remove(item_id).is_some() {
            for existing in data.all_items.iter_mut() {
                if existing.id == item_id {
                    existing.status = QueueItemStatus::COMPLETED;
                    existing.finished_at = Some(chrono::Utc::now());
                    break;
                }
            }
            true
        } else {
            false
        }
    }

    /// Fail a specific item by ID.
    pub fn fail_current(&self, item_id: &str) -> bool {
        let mut data = recover_poisoned(self.data.lock());
        if data.current_items.remove(item_id).is_some() {
            for existing in data.all_items.iter_mut() {
                if existing.id == item_id {
                    existing.status = QueueItemStatus::FAILED;
                    existing.finished_at = Some(chrono::Utc::now());
                    break;
                }
            }
            true
        } else {
            false
        }
    }

    /// Mark a running item as GRADING: its agent phase finished and verification
    /// (grading) continues in a detached task. The item stays in `current_items`
    /// — the grading task owns its terminal transition (complete/fail/cancel are
    /// idempotent against an already-cancelled item because cancel removes it
    /// from `current_items` first). Only a RUNNING item can transition; a
    /// terminal or cancelled item is left untouched.
    pub fn mark_grading_current(&self, item_id: &str) -> bool {
        let mut data = recover_poisoned(self.data.lock());
        let mut found = false;
        if let Some(item) = data.current_items.get_mut(item_id) {
            if item.status == QueueItemStatus::RUNNING {
                item.status = QueueItemStatus::GRADING;
                found = true;
            }
        }
        for existing in data.all_items.iter_mut() {
            if existing.id == item_id && existing.status == QueueItemStatus::RUNNING {
                existing.status = QueueItemStatus::GRADING;
                found = true;
                break;
            }
        }
        found
    }

    /// Cancel a specific item by ID.
    pub fn cancel_item(&self, item_id: &str) -> bool {
        let mut data = recover_poisoned(self.data.lock());
        let was_in_queue = data.inner.iter().any(|item| item.id == item_id);
        for item in data.all_items.iter_mut() {
            if item.id == item_id {
                item.cancel();
                if was_in_queue {
                    data.inner.retain(|item| item.id != item_id);
                }
                // Also remove from current_items if it was running
                data.current_items.remove(item_id);
                return true;
            }
        }
        false
    }

    /// Clear all pending items.
    pub fn clear_pending(&self) {
        let mut data = recover_poisoned(self.data.lock());
        data.inner
            .retain(|item| item.status != QueueItemStatus::PENDING);
        data.all_items
            .retain(|item| item.status != QueueItemStatus::PENDING);
    }

    /// Clear terminal items (COMPLETED, FAILED, CANCELLED).
    /// Only removes items that are in the inner queue AND have terminal status.
    /// Does NOT affect items already polled (RUNNING in current_items) or
    /// pending items still waiting in the queue.
    pub fn clear_terminal_items(&self) -> usize {
        let mut data = recover_poisoned(self.data.lock());
        // Only remove COMPLETED and CANCELLED — keep FAILED items visible for retry.
        let removed = data
            .inner
            .iter()
            .filter(|item| {
                matches!(
                    item.status,
                    QueueItemStatus::COMPLETED | QueueItemStatus::CANCELLED
                )
            })
            .count();
        data.inner.retain(|item| {
            !matches!(
                item.status,
                QueueItemStatus::COMPLETED | QueueItemStatus::CANCELLED
            )
        });
        data.all_items.retain(|item| {
            !matches!(
                item.status,
                QueueItemStatus::COMPLETED | QueueItemStatus::CANCELLED
            )
        });
        removed
    }

    /// Clear ALL items from the queue, including pending and running.
    /// Returns the number of items removed.
    pub fn clear_all(&self) -> usize {
        let mut data = recover_poisoned(self.data.lock());
        let removed = data.all_items.len();
        data.inner.clear();
        data.all_items.clear();
        data.current_items.clear();
        removed
    }

    /// Retry a failed item by re-adding it to the queue.
    /// Lock is released before calling self.add() to avoid deadlock
    /// (std::sync::Mutex is not reentrant).
    pub fn retry_item(&self, item_id: &str) -> Option<BenchmarkQueueItem> {
        let new_item = {
            let mut data = recover_poisoned(self.data.lock());
            let mut found = None;
            for item in data.all_items.iter_mut() {
                if item.id == item_id && item.status == QueueItemStatus::FAILED {
                    found = Some(item.retry());
                    break;
                }
            }
            found
            // MutexGuard dropped here — lock released before add()
        };

        if let Some(ref item) = new_item {
            self.add(item.clone());
        }
        new_item
    }

    /// Set the session ID on a queue item.
    pub fn set_session_id(&self, item_id: &str, session_id: String) {
        let mut data = recover_poisoned(self.data.lock());
        for item in data.all_items.iter_mut() {
            if item.id == item_id {
                item.session_id = Some(session_id);
                break;
            }
        }
    }

    /// Get the session ID currently linked to an item, if any.
    /// Used by cancellation so a running item's session (and its Docker
    /// container) can be aborted alongside the queue entry.
    pub fn session_id_for(&self, item_id: &str) -> Option<String> {
        let data = recover_poisoned(self.data.lock());
        data.all_items
            .iter()
            .find(|item| item.id == item_id)
            .and_then(|item| item.session_id.clone())
    }

    /// Get all items (pending, running, completed).
    pub fn get_all_items(&self) -> Vec<BenchmarkQueueItem> {
        let data = recover_poisoned(self.data.lock());
        data.all_items.clone()
    }

    /// Get pending items only.
    pub fn get_pending_items(&self) -> Vec<BenchmarkQueueItem> {
        let data = recover_poisoned(self.data.lock());
        data.all_items
            .iter()
            .filter(|item| item.status == QueueItemStatus::PENDING)
            .cloned()
            .collect()
    }
    /// Returns a future that resolves when the queue may have new items.
    /// Used by the queue worker to avoid busy-polling.
    pub async fn wait_for_item(&self) {
        self.notifier.notified().await;
    }

    /// Wake the queue worker — used when a worker slot frees up
    /// (not when items are added, which is handled by add_all).
    pub fn notify_capacity(&self) {
        self.notifier.notify_one();
    }
}

impl Default for BenchmarkQueue {
    fn default() -> Self {
        Self::new()
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: a panic while holding the queue lock must not permanently
    /// break the queue. Previously every recover_poisoned(`.lock())` panicked on the
    /// poisoned lock, taking the whole app down with it.
    #[test]
    fn queue_recovers_from_poisoned_lock() {
        let queue = BenchmarkQueue::new();

        // Poison the internal mutex: panic while holding the lock.
        let data = std::sync::Arc::clone(&queue.data);
        let handle = std::thread::spawn(move || {
            let _guard = recover_poisoned(data.lock());
            panic!("boom");
        });
        assert!(handle.join().is_err());

        // Must not panic — with poison recovery every access still works.
        assert!(queue.get_all_items().is_empty());
        queue.add(crate::models::queue_item::BenchmarkQueueItem::new(
            "reference".to_string(),
            "default".to_string(),
            None,
            "java".to_string(),
            "two-fer".to_string(),
            false,
        ));
        assert_eq!(queue.get_all_items().len(), 1);
    }

    /// mark_grading_current transitions only a RUNNING item; terminal or
    /// cancelled items are untouched, and unknown ids report false.
    #[test]
    fn mark_grading_current_transitions_running_only() {
        let queue = BenchmarkQueue::new();
        let make = |exercise: &str| {
            crate::models::queue_item::BenchmarkQueueItem::new(
                "pi".to_string(),
                "m".to_string(),
                None,
                "python".to_string(),
                exercise.to_string(),
                false,
            )
        };
        queue.add(make("running-item"));
        queue.add(make("done-item"));

        // Poll both so they are RUNNING and in current_items.
        let first = queue.poll_next().expect("first");
        let second = queue.poll_next().expect("second");

        // Complete the second one, then try to move it to GRADING.
        queue.complete_current(&second.id);
        assert!(!queue.mark_grading_current(&second.id));
        let done = queue
            .get_all_items()
            .into_iter()
            .find(|i| i.id == second.id)
            .expect("second item");
        assert_eq!(done.status, QueueItemStatus::COMPLETED);

        // The RUNNING item transitions; unknown ids report false.
        assert!(queue.mark_grading_current(&first.id));
        assert!(!queue.mark_grading_current("no-such-item"));
        let running = queue
            .get_all_items()
            .into_iter()
            .find(|i| i.id == first.id)
            .expect("first item");
        assert_eq!(running.status, QueueItemStatus::GRADING);

        // Terminal finalize still works from GRADING (complete_current does
        // not inspect the pre-transition status).
        assert!(queue.complete_current(&first.id));
        let finished = queue
            .get_all_items()
            .into_iter()
            .find(|i| i.id == first.id)
            .expect("first item");
        assert_eq!(finished.status, QueueItemStatus::COMPLETED);
    }

    /// An MMLU item with a concurrency override + batch id, built the way the
    /// scheduler builds them.
    fn mmlu_override_item(exercise: &str, batch: &str, permits: u8) -> BenchmarkQueueItem {
        BenchmarkQueueItem::with_category(
            "direct".to_string(),
            "m".to_string(),
            None,
            "college_biology".to_string(),
            exercise.to_string(),
            false,
            benchmark_types::Category::Mmlu,
        )
        .with_mmlu_batch_id(Some(batch.to_string()))
        .with_mmlu_parallelism(Some(permits))
    }

    fn plain_item(exercise: &str) -> BenchmarkQueueItem {
        BenchmarkQueueItem::new(
            "pi".to_string(),
            "m".to_string(),
            None,
            "python".to_string(),
            exercise.to_string(),
            false,
        )
    }

    /// The global lane skips MMLU override items and keeps the relative order
    /// of everything else; the override items stay pending for the MMLU lane.
    #[test]
    fn poll_next_global_skips_override_items_preserving_order() {
        let queue = BenchmarkQueue::new();
        queue.add(plain_item("global-1"));
        queue.add(mmlu_override_item("mmlu-1", "batch-a", 4));
        queue.add(plain_item("global-2"));
        queue.add(mmlu_override_item("mmlu-2", "batch-a", 4));

        let first = queue.poll_next_global().expect("global-1");
        assert_eq!(first.exercise, "global-1");
        let second = queue.poll_next_global().expect("global-2");
        assert_eq!(second.exercise, "global-2", "FIFO order among global items");
        assert!(
            queue.poll_next_global().is_none(),
            "only override items remain pending"
        );

        // Both override items are still pending (never marked RUNNING by the
        // global lane) and visible to the MMLU lane's scan.
        let pending = queue.get_pending_items();
        assert_eq!(pending.len(), 2);
        assert!(pending.iter().all(|i| i.is_mmlu_override()));
        let overrides = queue.pending_mmlu_overrides();
        assert_eq!(overrides.len(), 2);
        assert_eq!(overrides[0].1, "batch-a");
        assert_eq!(overrides[0].2, 4);
    }

    /// An override item missing its batch id is not an override item: the
    /// global lane runs it (it can never key a batch semaphore).
    #[test]
    fn override_item_without_batch_id_falls_back_to_global_lane() {
        let queue = BenchmarkQueue::new();
        let orphan = BenchmarkQueueItem::with_category(
            "direct".to_string(),
            "m".to_string(),
            None,
            "college_biology".to_string(),
            "mmlu-orphan".to_string(),
            false,
            benchmark_types::Category::Mmlu,
        )
        .with_mmlu_parallelism(Some(4)); // no batch id
        queue.add(orphan);

        assert!(!queue
            .get_all_items()
            .into_iter()
            .next()
            .expect("item")
            .is_mmlu_override());
        let polled = queue.poll_next_global().expect("orphan dispatched");
        assert_eq!(polled.exercise, "mmlu-orphan");
        assert!(queue.pending_mmlu_overrides().is_empty());
    }

    /// The QA lane generalization: an override item in any QA category (not
    /// just MMLU) is skipped by the global lane and scanned by the QA lane —
    /// the run-parameter fields keep their `mmlu_` names for every QA
    /// category.
    #[test]
    fn qa_override_items_take_the_qa_lane_across_categories() {
        let queue = BenchmarkQueue::new();
        queue.add(plain_item("global-1"));
        queue.add(
            BenchmarkQueueItem::with_category(
                "direct".to_string(),
                "m".to_string(),
                None,
                "physics".to_string(),
                "gpqa-1".to_string(),
                false,
                benchmark_types::Category::Gpqa,
            )
            .with_mmlu_batch_id(Some("batch-g".to_string()))
            .with_mmlu_parallelism(Some(2)),
        );

        let first = queue.poll_next_global().expect("global-1");
        assert_eq!(first.exercise, "global-1");
        assert!(
            queue.poll_next_global().is_none(),
            "the GPQA override item stays pending for the QA lane"
        );
        let overrides = queue.pending_qa_overrides();
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides[0].1, "batch-g");
        assert_eq!(overrides[0].2, 2);
        assert_eq!(
            queue.pending_mmlu_overrides().len(),
            1,
            "the MMLU-era accessor is the same lane"
        );
    }

    /// poll_by_id dispatches exactly the named pending item and reports
    /// false-y for ids that are unknown or already gone.
    #[test]
    fn poll_by_id_polls_exactly_the_named_item() {
        let queue = BenchmarkQueue::new();
        queue.add(plain_item("keep"));
        queue.add(mmlu_override_item("mmlu-x", "batch-b", 2));
        let target = queue
            .get_pending_items()
            .into_iter()
            .find(|i| i.exercise == "mmlu-x")
            .expect("target");

        let polled = queue.poll_by_id(&target.id).expect("polled");
        assert_eq!(polled.id, target.id);
        assert_eq!(polled.status, QueueItemStatus::RUNNING);
        // The other item is untouched and still pending.
        let remaining = queue.get_pending_items();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].exercise, "keep");

        // Second poll by the same id: gone.
        assert!(queue.poll_by_id(&target.id).is_none());
        assert!(queue.poll_by_id("no-such-id").is_none());
    }
}
