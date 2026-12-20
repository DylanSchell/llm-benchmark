//! BenchmarkSession - mirrors Java BenchmarkSession.java
//! Represents a running benchmark with SSE streaming support.

use crate::models::status::RunStatus;
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use uuid::Uuid;

/// A benchmark session with SSE output streaming.
/// Uses broadcast channels so multiple SSE clients can all receive live output,
/// and accumulated_output is always kept in sync for server-side rendering.
#[derive(Debug, Serialize)]
pub struct BenchmarkSession {
    pub id: String,
    pub agent_name: String,
    pub languages: Vec<String>,
    pub model: String,
    /// Benchmark family (default `Polyglot`). AoC runs carry `Aoc2015`.
    pub category: benchmark_types::Category,
    /// AoC seed user (drives input generation). Only used for `Aoc2015` runs.
    pub aoc_user: Option<String>,
    /// MMLU sampling seed: the seed of the stratified draw that produced this
    /// session's question. Only used for `Mmlu` runs.
    #[serde(default)]
    pub mmlu_seed: Option<u64>,
    /// Number of few-shot exemplars the MMLU prompt carries (0 or 5). Only
    /// used for `Mmlu` runs.
    #[serde(default)]
    pub mmlu_shots: Option<u8>,
    /// Pi thinking level: off, minimal, low, medium, high, xhigh (optional)
    pub thinking_level: Option<String>,
    pub exercise_name: Option<String>,
    pub retry: bool,
    pub status: RunStatus,
    pub completed_exercises: u32,
    pub total_exercises: i32,
    pub progress: f64,
    /// Shared accumulated output — updated by the output consumer so
    /// server-side template rendering always has the latest data.
    #[serde(skip)]
    pub(crate) accumulated_output: Arc<Mutex<Vec<String>>>,
    pub error_message: Option<String>,
    pub timeout_ms: u64,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    /// Broadcast sender — one producer (the agent), many consumers (SSE streams).
    /// Created at session construction time so output is never lost.
    #[serde(skip)]
    pub(crate) msg_tx: broadcast::Sender<String>,
}

impl BenchmarkSession {
    /// Create a new benchmark session.
    /// Uses a broadcast channel (1024 capacity) so multiple SSE clients
    /// can all receive live output, and accumulated_output is always in sync.
    pub fn new(
        agent_name: String,
        languages: Vec<String>,
        model: String,
        thinking_level: Option<String>,
        exercise_name: Option<String>,
        retry: bool,
        timeout_ms: u64,
    ) -> Self {
        Self::with_category(
            agent_name,
            languages,
            model,
            thinking_level,
            exercise_name,
            retry,
            timeout_ms,
            benchmark_types::Category::Polyglot,
        )
    }

    /// Create a session with an explicit category.
    // Public API: these arguments are one options struct short, but collapsing them
    // changes every caller (4 of them) rather than just this file.
    #[allow(clippy::too_many_arguments)]
    pub fn with_category(
        agent_name: String,
        languages: Vec<String>,
        model: String,
        thinking_level: Option<String>,
        exercise_name: Option<String>,
        retry: bool,
        timeout_ms: u64,
        category: benchmark_types::Category,
    ) -> Self {
        let (msg_tx, _rx) = broadcast::channel::<String>(1024);
        Self {
            id: Uuid::new_v4().to_string(),
            agent_name,
            languages,
            model,
            category,
            aoc_user: None,
            mmlu_seed: None,
            mmlu_shots: None,
            thinking_level,
            exercise_name,
            retry,
            status: RunStatus::PENDING,
            completed_exercises: 0,
            total_exercises: 0,
            progress: 0.0,
            accumulated_output: Arc::new(Mutex::new(Vec::new())),
            error_message: None,
            timeout_ms,
            started_at: None,
            finished_at: None,
            msg_tx,
        }
    }
}

impl BenchmarkSession {
    /// Set the benchmark category (builder-style).
    pub fn with_category_value(mut self, category: benchmark_types::Category) -> Self {
        self.category = category;
        self
    }

    /// Set the AoC seed user (builder-style).
    pub fn with_aoc_user(mut self, user: Option<String>) -> Self {
        self.aoc_user = user;
        self
    }

    /// Set the MMLU sampling seed (builder-style).
    pub fn with_mmlu_seed(mut self, seed: Option<u64>) -> Self {
        self.mmlu_seed = seed;
        self
    }

    /// Set the MMLU few-shot count (builder-style).
    pub fn with_mmlu_shots(mut self, shots: Option<u8>) -> Self {
        self.mmlu_shots = shots;
        self
    }
}

impl Clone for BenchmarkSession {
    fn clone(&self) -> Self {
        Self {
            id: self.id.clone(),
            agent_name: self.agent_name.clone(),
            languages: self.languages.clone(),
            model: self.model.clone(),
            category: self.category,
            aoc_user: self.aoc_user.clone(),
            mmlu_seed: self.mmlu_seed,
            mmlu_shots: self.mmlu_shots,
            thinking_level: self.thinking_level.clone(),
            exercise_name: self.exercise_name.clone(),
            retry: self.retry,
            status: self.status,
            completed_exercises: self.completed_exercises,
            total_exercises: self.total_exercises,
            progress: self.progress,
            accumulated_output: Arc::clone(&self.accumulated_output),
            error_message: self.error_message.clone(),
            timeout_ms: self.timeout_ms,
            started_at: self.started_at,
            finished_at: self.finished_at,
            msg_tx: self.msg_tx.clone(),
        }
    }
}

impl BenchmarkSession {
    /// Set up an SSE subscriber for this session.
    /// Returns a fresh receiver that will get all future messages.
    /// Historical output is read directly (not pushed through the broadcast channel)
    /// so the live stream starts immediately without buffer backlog.
    pub fn setup_sse(&self) -> broadcast::Receiver<String> {
        self.msg_tx.subscribe()
    }

    /// Emit output: appends to accumulated_output (ring-buffer capped at MAX_LINES) and broadcasts to all SSE subscribers.
    pub fn emit_output(&mut self, message: &str) {
        const MAX_LINES: usize = 10_000;
        if let Ok(mut out) = self.accumulated_output.lock() {
            if out.len() >= MAX_LINES {
                out.remove(0);
            }
            out.push(message.to_string());
        }
        // Ignore send errors — no subscribers means nobody is listening.
        let _ = self.msg_tx.send(message.to_string());
    }

    /// Mark session as running.
    pub fn start(&mut self) {
        self.status = RunStatus::RUNNING;
        self.started_at = Some(Utc::now());
    }

    /// Mark session as completed.
    pub fn complete(&mut self) {
        self.status = RunStatus::COMPLETED;
        self.finished_at = Some(Utc::now());
        self.progress = if self.total_exercises > 0 {
            (self.completed_exercises as f64 / self.total_exercises as f64) * 100.0
        } else {
            100.0
        };
    }

    /// Cancel the session.
    pub fn cancel(&mut self) {
        self.status = RunStatus::CANCELLED;
        self.finished_at = Some(Utc::now());
        self.emit_output("Cancelled by user");
    }

    /// Force complete (for shutdown).
    pub fn force_complete(&mut self) {
        self.cancel();
    }

    /// Increment completed exercise count.
    pub fn increment_completed(&mut self) {
        self.completed_exercises += 1;
        if self.total_exercises > 0 {
            self.progress = (self.completed_exercises as f64 / self.total_exercises as f64) * 100.0;
        }
    }

    /// Set total exercise count.
    pub fn set_total_exercises(&mut self, total: i32) {
        self.total_exercises = total;
    }

    /// Set error message.
    pub fn set_error_message(&mut self, error: &str) {
        self.error_message = Some(error.to_string());
    }

    /// Get the language (first language, for API compatibility).
    pub fn language(&self) -> String {
        self.languages.first().cloned().unwrap_or_default()
    }

    /// Get progress as a display string.
    pub fn progress_display(&self) -> String {
        format!("{:.1}%", self.progress)
    }

    /// Creates an output consumer closure that broadcasts to all SSE subscribers
    /// AND updates accumulated_output so server-side rendering always has data.
    pub fn make_output_consumer(&self) -> Box<dyn Fn(&str) + Send + Sync> {
        let tx = self.msg_tx.clone();
        let accumulated = Arc::clone(&self.accumulated_output);
        Box::new(move |message: &str| {
            // Update accumulated output so server-side rendering works for any visitor
            if let Ok(mut out) = accumulated.lock() {
                out.push(message.to_string());
            }
            // Broadcast to all SSE subscribers (multiple users)
            let _ = tx.send(message.to_string());
        })
    }

    /// Get accumulated output as a concatenated string.
    /// Mirrors Java BenchmarkSession.getAccumulatedOutput().
    pub fn get_accumulated_output(&self) -> String {
        self.accumulated_output
            .lock()
            .map(|v| v.join(""))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MMLU params default to `None` on a fresh session and survive the
    /// builders and `Clone` (the queue processor copies sessions through both).
    #[test]
    fn mmlu_params_default_set_and_clone() {
        let session = BenchmarkSession::new(
            "direct".to_string(),
            vec!["college_biology".to_string()],
            "m".to_string(),
            None,
            Some("college_biology-0001".to_string()),
            false,
            300_000,
        );
        assert_eq!(session.mmlu_seed, None);
        assert_eq!(session.mmlu_shots, None);

        let session = session
            .with_category_value(benchmark_types::Category::Mmlu)
            .with_mmlu_seed(Some(7))
            .with_mmlu_shots(Some(5));
        assert_eq!(session.mmlu_seed, Some(7));
        assert_eq!(session.mmlu_shots, Some(5));

        let cloned = session.clone();
        assert_eq!(cloned.mmlu_seed, Some(7));
        assert_eq!(cloned.mmlu_shots, Some(5));
    }
}
