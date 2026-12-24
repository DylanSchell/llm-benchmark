//! BenchmarkQueueItem - mirrors Java BenchmarkQueueItem.java
//! Represents a single item in the benchmark queue.

use crate::models::status::RunStatus;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Status of a queue item (separate from RunStatus for the queue).
///
/// SCREAMING_CASE is the serde wire format the queue persists and the dashboard
/// renders, so `clippy::upper_case_acronyms` would change what both consume.
#[allow(clippy::upper_case_acronyms)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueueItemStatus {
    PENDING,
    RUNNING,
    /// Mirrors `RunStatus::GRADING`: agent phase done, grading still running in
    /// a detached task. Active, not terminal — the verdict is not saved yet.
    GRADING,
    COMPLETED,
    FAILED,
    CANCELLED,
}

impl QueueItemStatus {
    /// Terminal = verdict saved. GRADING is deliberately excluded: a grading
    /// item is still in flight (detached grading task, pod alive) and may yet
    /// transition to COMPLETED/FAILED/CANCELLED.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::COMPLETED | Self::FAILED | Self::CANCELLED)
    }
}

impl From<RunStatus> for QueueItemStatus {
    fn from(status: RunStatus) -> Self {
        match status {
            RunStatus::PENDING => Self::PENDING,
            RunStatus::RUNNING => Self::RUNNING,
            RunStatus::GRADING => Self::GRADING,
            RunStatus::COMPLETED => Self::COMPLETED,
            RunStatus::FAILED => Self::FAILED,
            RunStatus::CANCELLED => Self::CANCELLED,
        }
    }
}

impl std::fmt::Display for QueueItemStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PENDING => write!(f, "PENDING"),
            Self::RUNNING => write!(f, "RUNNING"),
            Self::GRADING => write!(f, "GRADING"),
            Self::COMPLETED => write!(f, "COMPLETED"),
            Self::FAILED => write!(f, "FAILED"),
            Self::CANCELLED => write!(f, "CANCELLED"),
        }
    }
}

/// A single item in the benchmark queue.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkQueueItem {
    pub id: String,
    pub agent_name: String,
    pub model: String, // Required - no default model
    /// Pi thinking level: off, minimal, low, medium, high, xhigh (optional)
    pub thinking_level: Option<String>,
    pub language: String,
    pub exercise: String,
    /// Benchmark family (default `Polyglot`). AoC runs carry `Aoc2015`.
    pub category: benchmark_types::Category,
    /// AoC seed user (drives input generation). Only used for `Aoc2015` runs.
    #[serde(default)]
    pub aoc_user: Option<String>,
    /// MMLU sampling seed: the seed of the stratified draw that produced this
    /// question, recorded on the item so the run is reproducible from the
    /// queue (and the saved result) alone. Only used for `Mmlu` runs.
    #[serde(default)]
    pub mmlu_seed: Option<u64>,
    /// Number of few-shot exemplars the MMLU prompt carries (0 or 5). Only
    /// used for `Mmlu` runs.
    #[serde(default)]
    pub mmlu_shots: Option<u8>,
    /// Identity of the MMLU schedule (one UUID per schedule call) these items
    /// belong to, so a batch can be traced — and, with
    /// [`Self::mmlu_parallelism`], run under its own concurrency lane. Only
    /// used for `Mmlu` runs.
    #[serde(default)]
    pub mmlu_batch_id: Option<String>,
    /// Per-run concurrency override for an MMLU batch: when set, the batch
    /// runs under its own batch-scoped semaphore with this many permits —
    /// which may exceed the global queue parallelism. When `None`, the item
    /// runs under the global semaphore. Only used for `Mmlu` runs.
    #[serde(default)]
    pub mmlu_parallelism: Option<u8>,
    pub retry: bool,
    pub status: QueueItemStatus,
    pub session_id: Option<String>,
    pub scheduled_at: Option<DateTime<Utc>>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

impl BenchmarkQueueItem {
    /// Create a new queue item.
    pub fn new(
        agent_name: String,
        model: String, // Required - no default model
        thinking_level: Option<String>,
        language: String,
        exercise: String,
        retry: bool,
    ) -> Self {
        Self::with_category(
            agent_name,
            model,
            thinking_level,
            language,
            exercise,
            retry,
            benchmark_types::Category::Polyglot,
        )
    }

    /// Create a queue item with an explicit category.
    pub fn with_category(
        agent_name: String,
        model: String,
        thinking_level: Option<String>,
        language: String,
        exercise: String,
        retry: bool,
        category: benchmark_types::Category,
    ) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            agent_name,
            model,
            thinking_level,
            language,
            exercise,
            category,
            aoc_user: None,
            mmlu_seed: None,
            mmlu_shots: None,
            mmlu_batch_id: None,
            mmlu_parallelism: None,
            retry,
            status: QueueItemStatus::PENDING,
            session_id: None,
            scheduled_at: Some(Utc::now()),
            started_at: None,
            finished_at: None,
        }
    }

    /// Cancel a pending, running or grading item. A running item's in-flight
    /// session is cancelled separately by `QueueProcessor::cancel_queue_item`;
    /// a grading item's detached grading task is cancelled the same way (the
    /// cancellation token reaches the phase-B test/eval run).
    pub fn cancel(&mut self) {
        if matches!(
            self.status,
            QueueItemStatus::PENDING | QueueItemStatus::RUNNING | QueueItemStatus::GRADING
        ) {
            self.status = QueueItemStatus::CANCELLED;
            self.finished_at = Some(Utc::now());
        }
    }

    /// Retry: reset to pending in place and return the RESET entry (a clone
    /// of the post-reset state). Callers re-queue what is returned — the
    /// pre-reset state (FAILED + stale session fields) must never reach the
    /// pending queue or `all_items` again (issue #38's ghost row).
    pub fn retry(&mut self) -> Self {
        self.status = QueueItemStatus::PENDING;
        self.session_id = None;
        self.started_at = None;
        self.finished_at = None;
        self.clone()
    }

    /// The benchmark category as a lowercase string (for serialization/UI).
    pub fn category_str(&self) -> String {
        self.category.to_string()
    }

    /// Set the AoC seed user on this item.
    pub fn with_aoc_user(mut self, user: impl Into<String>) -> Self {
        self.aoc_user = Some(user.into());
        self
    }

    /// Set the MMLU sampling seed on this item (builder-style).
    pub fn with_mmlu_seed(mut self, seed: Option<u64>) -> Self {
        self.mmlu_seed = seed;
        self
    }

    /// Set the MMLU few-shot count on this item (builder-style).
    pub fn with_mmlu_shots(mut self, shots: Option<u8>) -> Self {
        self.mmlu_shots = shots;
        self
    }

    /// Set the MMLU batch identity on this item (builder-style).
    pub fn with_mmlu_batch_id(mut self, batch_id: Option<String>) -> Self {
        self.mmlu_batch_id = batch_id;
        self
    }

    /// Set the MMLU per-run concurrency override on this item (builder-style).
    pub fn with_mmlu_parallelism(mut self, parallelism: Option<u8>) -> Self {
        self.mmlu_parallelism = parallelism;
        self
    }

    /// Whether this item runs under the QA per-run concurrency lane: it
    /// carries both a parallelism override and the batch identity that keys
    /// its batch-scoped semaphore. An item with an override but no batch id
    /// (hand-edited queue JSON) is not an override item — it falls back to
    /// the global lane, where a missing batch key could never be resolved.
    ///
    /// The run-parameter fields keep their `mmlu_` names — the persisted
    /// queue format is frozen, and the tests that pin it predate the QA
    /// generalization; they are the QA run parameters for every direct QA
    /// category.
    pub fn is_qa_override(&self) -> bool {
        self.category.is_qa() && self.mmlu_parallelism.is_some() && self.mmlu_batch_id.is_some()
    }

    /// The MMLU-era name of [`Self::is_qa_override`]: identical behavior
    /// (every override item today is MMLU), kept for the call sites and the
    /// tests that predate the QA generalization. New code uses
    /// [`Self::is_qa_override`].
    pub fn is_mmlu_override(&self) -> bool {
        self.is_qa_override()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(status: QueueItemStatus) -> BenchmarkQueueItem {
        let mut item = BenchmarkQueueItem::new(
            "pi".to_string(),
            "model".to_string(),
            None,
            "python".to_string(),
            "series".to_string(),
            false,
        );
        item.status = status;
        item
    }

    /// Cancelling a running item must move it to CANCELLED; previously `cancel()`
    /// only handled PENDING, so a cancelled running item stayed RUNNING forever.
    #[test]
    fn cancel_marks_pending_and_running_items_cancelled() {
        let mut pending = item(QueueItemStatus::PENDING);
        pending.cancel();
        assert_eq!(pending.status, QueueItemStatus::CANCELLED);
        assert!(pending.finished_at.is_some());

        let mut running = item(QueueItemStatus::RUNNING);
        running.cancel();
        assert_eq!(running.status, QueueItemStatus::CANCELLED);
        assert!(running.finished_at.is_some());
    }

    /// Cancel during GRADING must be allowed: the grading task holds the
    /// cancellation token, so firing it kills the in-flight test/eval run.
    #[test]
    fn cancel_marks_grading_items_cancelled() {
        let mut grading = item(QueueItemStatus::GRADING);
        grading.cancel();
        assert_eq!(grading.status, QueueItemStatus::CANCELLED);
        assert!(grading.finished_at.is_some());
    }

    #[test]
    fn grading_is_not_terminal() {
        assert!(!QueueItemStatus::GRADING.is_terminal());
        assert!(QueueItemStatus::COMPLETED.is_terminal());
        assert!(QueueItemStatus::FAILED.is_terminal());
        assert!(QueueItemStatus::CANCELLED.is_terminal());
    }

    /// SCREAMING_CASE is the wire format the queue persists and the dashboard
    /// renders, so serde must round-trip the variant spelling verbatim.
    #[test]
    fn grading_serde_round_trip() {
        let json = serde_json::to_string(&QueueItemStatus::GRADING).unwrap();
        assert_eq!(json, "\"GRADING\"");
        let back: QueueItemStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(back, QueueItemStatus::GRADING);
    }

    /// `From<RunStatus>` must cover every variant, including GRADING.
    #[test]
    fn from_run_status_covers_grading() {
        assert_eq!(
            QueueItemStatus::from(RunStatus::GRADING),
            QueueItemStatus::GRADING
        );
    }

    #[test]
    fn cancel_leaves_terminal_items_alone() {
        for status in [
            QueueItemStatus::COMPLETED,
            QueueItemStatus::FAILED,
            QueueItemStatus::CANCELLED,
        ] {
            let mut item = item(status);
            item.cancel();
            assert_eq!(item.status, status);
        }
    }

    /// The MMLU params default to `None` and deserialize from files/JSON that
    /// predate them, and the builders set them when present.
    #[test]
    fn mmlu_params_default_and_round_trip() {
        // Absent keys (pre-MMLU queue JSON): both default to None.
        let plain = BenchmarkQueueItem::new(
            "direct".to_string(),
            "m".to_string(),
            None,
            "college_biology".to_string(),
            "college_biology-0001".to_string(),
            false,
        );
        assert_eq!(plain.mmlu_seed, None);
        assert_eq!(plain.mmlu_shots, None);
        assert_eq!(plain.mmlu_batch_id, None);
        assert_eq!(plain.mmlu_parallelism, None);

        // Builders record the run's seed and shots.
        let with_mmlu = BenchmarkQueueItem::with_category(
            "direct".to_string(),
            "m".to_string(),
            None,
            "college_biology".to_string(),
            "college_biology-0001".to_string(),
            false,
            benchmark_types::Category::Mmlu,
        )
        .with_mmlu_seed(Some(42))
        .with_mmlu_shots(Some(5));
        assert_eq!(with_mmlu.mmlu_seed, Some(42));
        assert_eq!(with_mmlu.mmlu_shots, Some(5));

        let json = serde_json::to_string(&with_mmlu).unwrap();
        assert!(json.contains("\"mmlu_seed\":42"));
        assert!(json.contains("\"mmlu_shots\":5"));
        let back: BenchmarkQueueItem = serde_json::from_str(&json).unwrap();
        assert_eq!(back.mmlu_seed, Some(42));
        assert_eq!(back.mmlu_shots, Some(5));

        // Explicit nulls deserialize to None as well.
        let json = r#"{"id":"x","agent_name":"direct","model":"m","thinking_level":null,"language":"l","exercise":"e","category":"mmlu","retry":false,"status":"PENDING","session_id":null,"scheduled_at":null,"started_at":null,"finished_at":null,"mmlu_seed":null,"mmlu_shots":null}"#;
        let back: BenchmarkQueueItem = serde_json::from_str(json).unwrap();
        assert_eq!(back.mmlu_seed, None);
        assert_eq!(back.mmlu_shots, None);
    }

    /// The batch identity and concurrency override default to `None`, survive
    /// a serde round trip, and leave pre-batch queue JSON (which lacks the
    /// keys entirely, or carries explicit nulls) deserializable.
    #[test]
    fn mmlu_batch_fields_default_round_trip_and_old_json_compat() {
        // Builders set both fields.
        let item = BenchmarkQueueItem::with_category(
            "direct".to_string(),
            "m".to_string(),
            None,
            "college_biology".to_string(),
            "college_biology-0001".to_string(),
            false,
            benchmark_types::Category::Mmlu,
        )
        .with_mmlu_batch_id(Some("batch-123".to_string()))
        .with_mmlu_parallelism(Some(8));
        assert_eq!(item.mmlu_batch_id.as_deref(), Some("batch-123"));
        assert_eq!(item.mmlu_parallelism, Some(8));

        let json = serde_json::to_string(&item).unwrap();
        assert!(json.contains("\"mmlu_batch_id\":\"batch-123\""));
        assert!(json.contains("\"mmlu_parallelism\":8"));
        let back: BenchmarkQueueItem = serde_json::from_str(&json).unwrap();
        assert_eq!(back.mmlu_batch_id.as_deref(), Some("batch-123"));
        assert_eq!(back.mmlu_parallelism, Some(8));

        // Queue JSON written before the batch fields existed: absent keys.
        let legacy = r#"{"id":"x","agent_name":"direct","model":"m","thinking_level":null,"language":"l","exercise":"e","category":"mmlu","retry":false,"status":"PENDING","session_id":null,"scheduled_at":null,"started_at":null,"finished_at":null,"mmlu_seed":42,"mmlu_shots":5}"#;
        let back: BenchmarkQueueItem = serde_json::from_str(legacy).unwrap();
        assert_eq!(back.mmlu_seed, Some(42));
        assert_eq!(back.mmlu_batch_id, None);
        assert_eq!(back.mmlu_parallelism, None);

        // Explicit nulls behave like absent keys.
        let json = r#"{"id":"x","agent_name":"direct","model":"m","thinking_level":null,"language":"l","exercise":"e","category":"mmlu","retry":false,"status":"PENDING","session_id":null,"scheduled_at":null,"started_at":null,"finished_at":null,"mmlu_seed":null,"mmlu_shots":null,"mmlu_batch_id":null,"mmlu_parallelism":null}"#;
        let back: BenchmarkQueueItem = serde_json::from_str(json).unwrap();
        assert_eq!(back.mmlu_batch_id, None);
        assert_eq!(back.mmlu_parallelism, None);
    }

    /// `is_qa_override` generalizes the MMLU override lane to every QA
    /// category (the run-parameter fields keep their `mmlu_` names, so the
    /// same fields drive it); `is_mmlu_override` stays as its alias with
    /// identical behavior. A non-QA category never takes the lane, even with
    /// the fields set, and a QA item missing either field falls back to the
    /// global lane.
    #[test]
    fn qa_override_lane_covers_every_qa_category() {
        let qa_categories = [
            benchmark_types::Category::Mmlu,
            benchmark_types::Category::Gpqa,
            benchmark_types::Category::MmluPro,
            benchmark_types::Category::Aime,
        ];
        for category in qa_categories {
            let item = BenchmarkQueueItem::with_category(
                "direct".to_string(),
                "m".to_string(),
                None,
                "l".to_string(),
                "e".to_string(),
                false,
                category,
            )
            .with_mmlu_batch_id(Some("batch-1".to_string()))
            .with_mmlu_parallelism(Some(4));
            assert!(
                item.is_qa_override(),
                "{category:?} override item takes the QA lane"
            );
            assert_eq!(
                item.is_mmlu_override(),
                item.is_qa_override(),
                "the MMLU-era name is an alias"
            );
        }

        // A non-QA category never takes the lane, even with the fields set.
        let plain = BenchmarkQueueItem::with_category(
            "pi".to_string(),
            "m".to_string(),
            None,
            "python".to_string(),
            "e".to_string(),
            false,
            benchmark_types::Category::Polyglot,
        )
        .with_mmlu_batch_id(Some("batch-1".to_string()))
        .with_mmlu_parallelism(Some(4));
        assert!(!plain.is_qa_override());
        assert!(!plain.is_mmlu_override());

        // A QA item missing either field falls back to the global lane.
        let no_batch = BenchmarkQueueItem::with_category(
            "direct".to_string(),
            "m".to_string(),
            None,
            "l".to_string(),
            "e".to_string(),
            false,
            benchmark_types::Category::Gpqa,
        )
        .with_mmlu_parallelism(Some(4));
        assert!(!no_batch.is_qa_override());
        let no_parallelism = BenchmarkQueueItem::with_category(
            "direct".to_string(),
            "m".to_string(),
            None,
            "l".to_string(),
            "e".to_string(),
            false,
            benchmark_types::Category::Gpqa,
        )
        .with_mmlu_batch_id(Some("batch-1".to_string()));
        assert!(!no_parallelism.is_qa_override());
    }
}
