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
        // Update all_items so get_all_items() reflects RUNNING status. Every
        // same-id entry is updated, not just the first: a transient duplicate
        // must never leave a stale row behind (issue #38 hardening).
        for existing in data.all_items.iter_mut() {
            if existing.id == item.id {
                *existing = item.clone();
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

    /// Retry a failed item by id: reset its `all_items` entry in place
    /// (`BenchmarkQueueItem::retry`) and push the RESET entry onto the
    /// pending queue — `inner` only. Never `add()`: that appends a second
    /// `all_items` entry for the same id, and `mark_running`/`complete_current`
    /// update only the first same-id entry, so the appended clone stays FAILED
    /// forever — the ghost row of issue #38. Returns the reset (PENDING) entry.
    pub fn retry_item(&self, item_id: &str) -> Option<BenchmarkQueueItem> {
        let reset = {
            let mut data = recover_poisoned(self.data.lock());
            let mut found = None;
            for item in data.all_items.iter_mut() {
                if item.id == item_id && item.status == QueueItemStatus::FAILED {
                    found = Some(item.retry());
                    break;
                }
            }
            if let Some(ref item) = found {
                data.inner.push_back(item.clone());
            }
            found
        };
        if reset.is_some() {
            // Wake the worker outside the lock, the way add() does.
            self.notifier.notify_waiters();
        }
        reset
    }

    /// Re-queue every FAILED item (any category) — the bulk counterpart of
    /// [`Self::retry_item`], without its ghost-row path: each FAILED entry in
    /// `all_items` is reset IN PLACE to PENDING (the same field reset
    /// [`BenchmarkQueueItem::retry`] performs — status, `session_id`,
    /// `started_at`, `finished_at`) and a clone of the RESET entry is pushed
    /// onto the pending queue. No pre-retry clone, no second `all_items`
    /// entry, no duplicate ids, one `notify_waiters` for the whole batch.
    ///
    /// A stale FAILED clone in the pending queue — an artifact of the
    /// pre-#38 single-item retry path, which the current `retry_item` no
    /// longer produces — is dropped for the re-queued ids, so exactly one
    /// pending entry per id survives. The retain is purely defensive now.
    ///
    /// Returns the re-queued (reset) items in `all_items` insertion order.
    pub fn retry_failed(&self) -> Vec<BenchmarkQueueItem> {
        let mut data = recover_poisoned(self.data.lock());
        let failed_ids: std::collections::HashSet<String> = data
            .all_items
            .iter()
            .filter(|item| item.status == QueueItemStatus::FAILED)
            .map(|item| item.id.clone())
            .collect();
        if failed_ids.is_empty() {
            return Vec::new();
        }
        // Drop the transient FAILED-clone artifact (if any) so the reset
        // clones below are the only pending entries for those ids.
        data.inner.retain(|item| {
            !(item.status == QueueItemStatus::FAILED && failed_ids.contains(&item.id))
        });

        let mut requeued = Vec::new();
        for item in data.all_items.iter_mut() {
            if item.status == QueueItemStatus::FAILED {
                item.status = QueueItemStatus::PENDING;
                item.session_id = None;
                item.started_at = None;
                item.finished_at = None;
                requeued.push(item.clone());
            }
        }
        for item in &requeued {
            data.inner.push_back(item.clone());
        }
        drop(data);
        // One wake-up for the whole batch, not one per item.
        self.notifier.notify_waiters();
        requeued
    }

    /// Remove every FAILED item from the queue view — from `all_items` (the
    /// display list) and from `inner` (the pending queue; the inner filter
    /// catches the transient FAILED-clone artifact the single-item retry path
    /// can leave behind). Returns the number removed from `all_items`.
    ///
    /// Permanent for the queue view: result files on disk are untouched, and
    /// a later schedule can still re-queue a failed question that has no
    /// saved result (the QA scheduler skips only questions WITH a result).
    pub fn remove_failed(&self) -> usize {
        let mut data = recover_poisoned(self.data.lock());
        let removed = data
            .all_items
            .iter()
            .filter(|item| item.status == QueueItemStatus::FAILED)
            .count();
        if removed == 0 {
            return 0;
        }
        data.inner
            .retain(|item| item.status != QueueItemStatus::FAILED);
        data.all_items
            .retain(|item| item.status != QueueItemStatus::FAILED);
        removed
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

    /// Get all non-terminal items — PENDING, RUNNING and GRADING.
    ///
    /// This is the set the schedulers de-dupe against: an item that is queued,
    /// running, or mid-grading must suppress a re-schedule of the same key
    /// exactly like a pending one does (issue #37 — de-dupe used to read only
    /// the pending items, so re-scheduling while a run was in flight
    /// double-queued the in-flight item). Terminal items never suppress:
    /// re-running a FAILED item is a retry, and re-benchmarking a COMPLETED
    /// one is a deliberate act.
    pub fn get_active_items(&self) -> Vec<BenchmarkQueueItem> {
        let data = recover_poisoned(self.data.lock());
        data.all_items
            .iter()
            .filter(|item| !item.status.is_terminal())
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

    /// get_active_items returns PENDING + RUNNING + GRADING and excludes every
    /// terminal state — the set the schedulers de-dupe against (issue #37):
    /// in-flight items must suppress a re-queue exactly like pending ones.
    #[test]
    fn get_active_items_covers_pending_running_grading_only() {
        let queue = BenchmarkQueue::new();
        let make = |id: &str| {
            BenchmarkQueueItem::new(
                "pi".to_string(),
                "m".to_string(),
                None,
                "python".to_string(),
                id.to_string(),
                false,
            )
        };

        let running = make("running");
        let grading = make("grading");
        let completed = make("completed");
        let failed = make("failed");
        let cancelled = make("cancelled");
        let pending = make("pending");
        for item in [
            &running, &grading, &completed, &failed, &cancelled, &pending,
        ] {
            queue.add(item.clone());
        }

        // Drive each into a distinct lifecycle state through the real transitions.
        assert_eq!(
            queue.poll_by_id(&running.id).expect("poll").status,
            QueueItemStatus::RUNNING
        );
        let p2 = queue.poll_by_id(&grading.id).expect("poll");
        assert!(queue.mark_grading_current(&p2.id));
        let p3 = queue.poll_by_id(&completed.id).expect("poll");
        assert!(queue.complete_current(&p3.id));
        let p4 = queue.poll_by_id(&failed.id).expect("poll");
        assert!(queue.fail_current(&p4.id));
        assert!(queue.cancel_item(&cancelled.id));

        let mut active: Vec<String> = queue.get_active_items().into_iter().map(|i| i.id).collect();
        active.sort();
        let mut expected = vec![grading.id.clone(), pending.id.clone(), running.id.clone()];
        expected.sort();
        assert_eq!(
            active, expected,
            "only PENDING/RUNNING/GRADING items are active"
        );

        // The pending-only accessor is unchanged: one PENDING item remains.
        assert_eq!(queue.get_pending_items().len(), 1);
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

    /// Add an item, dispatch it (RUNNING), then fail it — the way a real run
    /// leaves a FAILED entry in `all_items`. Returns the item id.
    fn make_failed(queue: &BenchmarkQueue, exercise: &str) -> String {
        let item = plain_item(exercise);
        let id = item.id.clone();
        queue.add(item);
        queue.poll_by_id(&id).expect("item dispatched");
        queue.fail_current(&id);
        id
    }

    /// The completed counterpart of [`make_failed`].
    fn make_completed(queue: &BenchmarkQueue, exercise: &str) -> String {
        let item = plain_item(exercise);
        let id = item.id.clone();
        queue.add(item);
        queue.poll_by_id(&id).expect("item dispatched");
        queue.complete_current(&id);
        id
    }

    /// `retry_failed` re-queues exactly the FAILED items: each is reset to
    /// PENDING in place (one `all_items` entry, insertion order preserved),
    /// a reset clone joins the pending queue exactly once, non-failed items
    /// are untouched, and the returned items are in `all_items` insertion
    /// order.
    #[test]
    fn retry_failed_requeues_exactly_the_failed_items() {
        let queue = BenchmarkQueue::new();
        queue.add(plain_item("pending-1"));
        let failed_1 = make_failed(&queue, "failed-1");
        let failed_2 = make_failed(&queue, "failed-2");
        make_completed(&queue, "completed-1");
        queue.add(plain_item("pending-2"));

        let requeued = queue.retry_failed();

        assert_eq!(requeued.len(), 2);
        assert_eq!(requeued[0].id, failed_1, "insertion order");
        assert_eq!(requeued[1].id, failed_2);
        for item in &requeued {
            assert_eq!(item.status, QueueItemStatus::PENDING);
            assert!(item.session_id.is_none());
            assert!(item.started_at.is_none());
            assert!(item.finished_at.is_none());
        }

        // all_items: the failed entries are PENDING exactly once, in their
        // original positions; nothing else moved or duplicated.
        let all = queue.get_all_items();
        assert_eq!(all.len(), 5);
        assert_eq!(
            all.iter().map(|i| i.exercise.as_str()).collect::<Vec<_>>(),
            vec![
                "pending-1",
                "failed-1",
                "failed-2",
                "completed-1",
                "pending-2"
            ],
            "insertion order is preserved"
        );
        assert_eq!(
            all.iter().filter(|i| i.id == failed_1).count(),
            1,
            "no duplicate all_items entry"
        );
        assert_eq!(
            all.iter().filter(|i| i.id == failed_2).count(),
            1,
            "no duplicate all_items entry"
        );
        let by_exercise: HashMap<&str, QueueItemStatus> = all
            .iter()
            .map(|i| (i.exercise.as_str(), i.status))
            .collect();
        assert_eq!(by_exercise["failed-1"], QueueItemStatus::PENDING);
        assert_eq!(by_exercise["failed-2"], QueueItemStatus::PENDING);
        assert_eq!(by_exercise["pending-1"], QueueItemStatus::PENDING);
        assert_eq!(by_exercise["pending-2"], QueueItemStatus::PENDING);
        assert_eq!(by_exercise["completed-1"], QueueItemStatus::COMPLETED);

        // inner: the two items that were already pending, then the two reset
        // clones — each id exactly once. (The guard is scoped: the poll below
        // re-locks the queue, and std Mutex is not reentrant.)
        {
            let data = recover_poisoned(queue.data.lock());
            assert_eq!(
                data.inner
                    .iter()
                    .map(|i| i.exercise.as_str())
                    .collect::<Vec<_>>(),
                vec!["pending-1", "pending-2", "failed-1", "failed-2"]
            );
            assert_eq!(data.inner.iter().filter(|i| i.id == failed_1).count(), 1);
        }

        // The re-queued items execute normally: they are dispatchable again.
        let polled = queue
            .poll_by_id(&failed_1)
            .expect("re-queued item is pollable");
        assert_eq!(polled.status, QueueItemStatus::RUNNING);
    }

    /// A stale FAILED clone left in the pending queue by the single-item
    /// retry bug is dropped when the bulk retry re-queues the same id:
    /// exactly one (reset, PENDING) entry per id survives in `inner`.
    #[test]
    fn retry_failed_drops_the_transient_failed_clone_from_inner() {
        let queue = BenchmarkQueue::new();
        let failed_id = make_failed(&queue, "failed-1");
        // The transient artifact: a FAILED clone sitting in inner.
        let mut artifact = plain_item("failed-1");
        artifact.id = failed_id.clone();
        artifact.status = QueueItemStatus::FAILED;
        recover_poisoned(queue.data.lock())
            .inner
            .push_back(artifact);

        let requeued = queue.retry_failed();

        assert_eq!(requeued.len(), 1);
        let data = recover_poisoned(queue.data.lock());
        assert_eq!(
            data.inner.len(),
            1,
            "the artifact is gone, the reset clone stays"
        );
        assert_eq!(data.inner[0].id, failed_id);
        assert_eq!(data.inner[0].status, QueueItemStatus::PENDING);
    }

    /// Issue #38 regression: a single-item retry must not leave a ghost row.
    /// The old path re-queued the PRE-retry FAILED clone via `add()`, which
    /// also appends to `all_items` — the id existed twice, and
    /// `mark_running`/`complete_current` only ever update the FIRST same-id
    /// entry, so the appended FAILED clone stayed FAILED for the lifetime of
    /// the process (and survived "Clear Completed/Cancelled", which keeps
    /// FAILED rows visible). The fix resets the entry in place and pushes the
    /// RESET entry onto the pending queue only.
    #[test]
    fn retry_item_leaves_no_ghost_row_through_completion() {
        let queue = BenchmarkQueue::new();
        let failed_id = make_failed(&queue, "ghost-1");

        // Sanity: exactly one entry, FAILED.
        assert_eq!(queue.get_all_items().len(), 1);

        let retried = queue.retry_item(&failed_id).expect("retry succeeds");
        assert_eq!(
            retried.status,
            QueueItemStatus::PENDING,
            "retry returns the reset entry, not the pre-retry FAILED clone"
        );
        assert!(
            retried.session_id.is_none()
                && retried.started_at.is_none()
                && retried.finished_at.is_none(),
            "the reset entry carries no stale session state"
        );

        // No ghost: still exactly one all_items entry, now PENDING.
        let entries: Vec<_> = queue
            .get_all_items()
            .into_iter()
            .filter(|i| i.id == failed_id)
            .collect();
        assert_eq!(
            entries.len(),
            1,
            "retry must not append a second all_items entry for the id"
        );
        assert_eq!(entries[0].status, QueueItemStatus::PENDING);

        // The pending queue holds exactly the reset entry.
        let pending: Vec<_> = queue
            .get_pending_items()
            .into_iter()
            .filter(|i| i.id == failed_id)
            .collect();
        assert_eq!(pending.len(), 1);

        // Run it to completion.
        let polled = queue.poll_next().expect("the reset entry is pollable");
        assert_eq!(polled.id, failed_id);
        assert_eq!(polled.status, QueueItemStatus::RUNNING);
        assert!(queue.complete_current(&failed_id));

        // Exactly one entry with the final status — no FAILED ghost anywhere.
        let final_entries: Vec<_> = queue
            .get_all_items()
            .into_iter()
            .filter(|i| i.id == failed_id)
            .collect();
        assert_eq!(final_entries.len(), 1, "exactly one entry after completion");
        assert_eq!(final_entries[0].status, QueueItemStatus::COMPLETED);
        assert!(
            !queue
                .get_all_items()
                .iter()
                .any(|i| i.status == QueueItemStatus::FAILED),
            "no FAILED ghost row survives the re-run"
        );
    }

    /// `remove_failed` removes exactly the FAILED items from BOTH
    /// collections (including the transient inner clone artifact) and
    /// returns the count removed from `all_items`.
    #[test]
    fn remove_failed_removes_exactly_the_failed_items() {
        let queue = BenchmarkQueue::new();
        queue.add(plain_item("pending-1"));
        let failed_1 = make_failed(&queue, "failed-1");
        let failed_2 = make_failed(&queue, "failed-2");
        make_completed(&queue, "completed-1");
        queue.add(plain_item("pending-2"));
        // Transient artifact in inner for one of the failed ids.
        let mut artifact = plain_item("failed-1");
        artifact.id = failed_1.clone();
        artifact.status = QueueItemStatus::FAILED;
        recover_poisoned(queue.data.lock())
            .inner
            .push_back(artifact);

        let removed = queue.remove_failed();

        assert_eq!(removed, 2, "the count is taken from all_items");
        let all = queue.get_all_items();
        assert_eq!(all.len(), 3);
        assert!(
            all.iter().all(|i| i.status != QueueItemStatus::FAILED),
            "no FAILED entry survives in all_items"
        );
        assert!(!all.iter().any(|i| i.id == failed_1 || i.id == failed_2));
        let by_exercise: HashMap<&str, QueueItemStatus> = all
            .iter()
            .map(|i| (i.exercise.as_str(), i.status))
            .collect();
        assert_eq!(by_exercise["pending-1"], QueueItemStatus::PENDING);
        assert_eq!(by_exercise["pending-2"], QueueItemStatus::PENDING);
        assert_eq!(by_exercise["completed-1"], QueueItemStatus::COMPLETED);

        let data = recover_poisoned(queue.data.lock());
        assert!(
            data.inner
                .iter()
                .all(|i| i.status != QueueItemStatus::FAILED),
            "the inner filter catches the transient clone artifact"
        );
        assert_eq!(data.inner.len(), 2, "only the two pending items remain");
    }

    /// Both bulk operations are no-ops on an empty queue and on a queue
    /// without FAILED items.
    #[test]
    fn retry_failed_and_remove_failed_are_noops_without_failed_items() {
        let queue = BenchmarkQueue::new();
        assert!(queue.retry_failed().is_empty(), "empty queue");
        assert_eq!(queue.remove_failed(), 0, "empty queue");

        queue.add(plain_item("pending-1"));
        make_completed(&queue, "completed-1");
        assert!(
            queue.retry_failed().is_empty(),
            "nothing to re-queue when nothing failed"
        );
        assert_eq!(queue.remove_failed(), 0);
        assert_eq!(queue.get_all_items().len(), 2, "nothing was removed");
        assert_eq!(queue.get_pending_items().len(), 1);
    }
}
