//! Queue routes - mirrors Java QueueController.java
//! REST API for queue management.

use super::AppState;
use axum::extract::{FromRequest, Path, Query, Request};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Extension;
use axum::Json;
use axum::Router;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::models::queue_item::{BenchmarkQueueItem, QueueItemStatus};

// =============================================================================
// Request/Response types
// =============================================================================

// Custom form extractor that handles repeated fields properly.
// Shared across routes (AoC scheduling also relies on it for repeated `days`).
pub struct FlexibleForm<T>(pub T);

impl<T, S> FromRequest<S> for FlexibleForm<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = (StatusCode, String);

    async fn from_request(req: Request, _state: &S) -> Result<Self, Self::Rejection> {
        // Extract form data as raw bytes first
        let body = axum::body::to_bytes(req.into_body(), 1_048_576)
            .await
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

        let body_str = String::from_utf8_lossy(&body);

        // Parse manually to handle repeated fields
        let mut pairs: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();

        for pair in body_str.split('&') {
            if let Some((key, value)) = pair.split_once('=') {
                let decoded_key = urlencoding::decode(key)
                    .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?
                    .into_owned();
                let decoded_value = urlencoding::decode(value)
                    .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?
                    .into_owned();
                pairs.entry(decoded_key).or_default().push(decoded_value);
            }
        }

        // Convert to URL-encoded format that serde_urlencoded can handle
        let mut flattened: Vec<(String, String)> = Vec::new();
        for (key, values) in pairs.into_iter() {
            if values.len() == 1 {
                flattened.push((key, values[0].clone()));
            } else {
                // For repeated fields, create a JSON array string
                let json_array = serde_json::to_string(&values)
                    .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
                flattened.push((key, json_array));
            }
        }

        let serialized = serde_urlencoded::to_string(&flattened)
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

        let request: T = serde_urlencoded::from_str(&serialized).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("Failed to deserialize form: {}", e),
            )
        })?;

        Ok(FlexibleForm(request))
    }
}

#[derive(Debug, Deserialize)]
pub struct ScheduleRequest {
    pub agent: String,
    #[serde(deserialize_with = "deserialize_vec_string")]
    pub languages: Vec<String>,
    pub model: String,
    /// Pi thinking level: off, minimal, low, medium, high, xhigh
    #[serde(default)]
    pub thinking_level: Option<String>,
    pub exercise: Option<String>,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub retry: bool,
}

/// Deserialize a form field that may appear multiple times into a Vec<String>.
/// Handles both single values, repeated fields from HTML forms, and JSON arrays.
pub(crate) fn deserialize_vec_string<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_vec(deserializer)
}

/// Deserialize a form field that may appear multiple times into a Vec<u32>.
/// Used by the AoC scheduling form's repeated `days` field.
pub(crate) fn deserialize_vec_u32<'de, D>(deserializer: D) -> Result<Vec<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_vec(deserializer)
}

/// Generic helper: deserialize a field that may be a single value, a JSON array
/// string (from [`FlexibleForm`]), or a real sequence into a `Vec<T>`.
///
/// Form values arrive as strings, so string elements are parsed with `T::from_str`
/// (which handles numeric types like `u32`) before falling back to `Deserialize`.
fn deserialize_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned + std::str::FromStr,
    T::Err: std::fmt::Display,
{
    use serde::de::{self, Visitor};
    use std::fmt;

    struct VecVisitor<T>(std::marker::PhantomData<T>);

    impl<'de, T> Visitor<'de> for VecVisitor<T>
    where
        T: serde::de::DeserializeOwned + std::str::FromStr,
        T::Err: std::fmt::Display,
    {
        type Value = Vec<T>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a string, JSON array string, or sequence")
        }

        fn visit_str<E>(self, v: &str) -> Result<Vec<T>, E>
        where
            E: de::Error,
        {
            // Check if it's a JSON array string (from our custom extractor). The
            // array holds raw string elements, so parse each one into `T`.
            if v.starts_with('[') && v.ends_with(']') {
                let raw: Vec<String> = serde_json::from_str(v)
                    .map_err(|e| de::Error::custom(format!("invalid JSON array: {e}")))?;
                raw.into_iter().map(|s| Self::parse_one(&s)).collect()
            } else {
                Self::parse_one(v).map(|x| vec![x])
            }
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Vec<T>, A::Error>
        where
            A: de::SeqAccess<'de>,
        {
            let mut vec = Vec::new();
            while let Some(s) = seq.next_element::<T>()? {
                vec.push(s);
            }
            Ok(vec)
        }
    }

    impl<T> VecVisitor<T>
    where
        T: std::str::FromStr,
        T::Err: std::fmt::Display,
    {
        fn parse_one<E: de::Error>(s: &str) -> Result<T, E> {
            s.parse::<T>()
                .map_err(|e| de::Error::custom(format!("invalid value '{s}': {e}")))
        }
    }

    deserializer.deserialize_any(VecVisitor::<T>(std::marker::PhantomData))
}

fn default_mode() -> String {
    "all".to_string()
}

#[derive(Debug, Serialize)]
pub struct QueueResponse {
    pub items: Vec<HashMap<String, String>>,
    pub pending: usize,
    pub running: usize,
    /// Items whose agent phase handed off to detached grading.
    pub grading: usize,
    pub completed: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub active_workers: usize,
    pub parallelism_limit: usize,
    /// 1-based page number (clamped to the last page; echoes 1 when empty).
    pub page: usize,
    /// Items per page (clamped to 1..=500, default 50).
    pub per_page: usize,
    /// Count AFTER the status filter — not the global total.
    pub total: usize,
    /// `ceil(total / per_page)`; 0 when the filtered set is empty.
    pub total_pages: usize,
}

#[derive(Debug, Deserialize)]
pub struct QueryParam {
    /// Exact SCREAMING_CASE status match (`PENDING`, `RUNNING`, …); absent or
    /// unknown values mean no filter (all items).
    pub status: Option<String>,
    /// 1-based page number. Absent/unparsable/0 clamps to 1 silently
    /// (see [`paginate_queue`]).
    #[serde(default, deserialize_with = "deserialize_lenient_usize")]
    pub page: Option<usize>,
    /// Items per page. Absent/unparsable or outside 1..=500 clamps to 50.
    #[serde(default, deserialize_with = "deserialize_lenient_usize")]
    pub per_page: Option<usize>,
}

/// Lenient `usize` query-param deserializer: query values arrive as strings,
/// and unparsable (or negative) ones deserialize to `None` instead of
/// rejecting the request — silent clamping is the house style for query
/// params, and [`paginate_queue`] applies the defaults. Absent values use
/// `#[serde(default)]` and never reach this function.
pub(crate) fn deserialize_lenient_usize<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<usize>, D::Error> {
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw.and_then(|s| s.parse().ok()))
}

/// Default items per page for the queue view.
pub(crate) const DEFAULT_QUEUE_PER_PAGE: usize = 50;
/// Upper bound for `per_page`; anything above it falls back to the default.
pub(crate) const MAX_QUEUE_PER_PAGE: usize = 500;

/// One page of the queue view: the filtered, page-sliced items plus the
/// pagination metadata both consumers — [`get_queue`] and the dashboard
/// handler — need, so the two views cannot diverge.
#[derive(Debug)]
pub(crate) struct PaginatedQueue {
    pub items: Vec<BenchmarkQueueItem>,
    pub page: usize,
    pub per_page: usize,
    /// Count AFTER filtering.
    pub total: usize,
    pub total_pages: usize,
}

/// The canonical status-filter value: an exact SCREAMING_CASE match against
/// the wire format, or `None` when absent or unknown. Unknown values are
/// silently ignored (the house style for query params), which means "no
/// filter, all items".
pub(crate) fn parse_status_filter(status: Option<&str>) -> Option<QueueItemStatus> {
    let status = status?;
    [
        QueueItemStatus::PENDING,
        QueueItemStatus::RUNNING,
        QueueItemStatus::GRADING,
        QueueItemStatus::COMPLETED,
        QueueItemStatus::FAILED,
        QueueItemStatus::CANCELLED,
    ]
    .into_iter()
    .find(|variant| variant.to_string() == status)
}

/// The canonical status-filter value as a template-facing string: the exact
/// SCREAMING_CASE spelling, or `""` for "no filter" (the UI's "All").
pub(crate) fn canonical_status_filter(status: Option<&str>) -> String {
    parse_status_filter(status)
        .map(|variant| variant.to_string())
        .unwrap_or_default()
}

/// Filter by status (exact SCREAMING_CASE match; absent/unknown → no
/// filter), keep `all_items` insertion order — never re-sort — and slice one
/// page out of the filtered set.
///
/// Silent clamping (house style for query params): page absent/0/unparsable
/// → 1; page beyond the last page → the last page (when total > 0; an empty
/// queue always echoes page 1); per_page outside 1..=500 →
/// [`DEFAULT_QUEUE_PER_PAGE`].
pub(crate) fn paginate_queue(
    items: &[BenchmarkQueueItem],
    status: Option<&str>,
    page: Option<usize>,
    per_page: Option<usize>,
) -> PaginatedQueue {
    let filtered: Vec<BenchmarkQueueItem> = match parse_status_filter(status) {
        Some(status) => items
            .iter()
            .filter(|item| item.status == status)
            .cloned()
            .collect(),
        None => items.to_vec(),
    };
    let total = filtered.len();
    let per_page = per_page
        .filter(|per_page| (1..=MAX_QUEUE_PER_PAGE).contains(per_page))
        .unwrap_or(DEFAULT_QUEUE_PER_PAGE);
    let total_pages = if total == 0 {
        0
    } else {
        total.div_ceil(per_page)
    };
    let page = if total == 0 {
        1
    } else {
        page.unwrap_or(1).max(1).min(total_pages)
    };
    let start = (page - 1).saturating_mul(per_page);
    let end = start.saturating_add(per_page).min(total);
    let items = filtered[start..end].to_vec();
    PaginatedQueue {
        items,
        page,
        per_page,
        total,
        total_pages,
    }
}

// =============================================================================
// Handlers
// =============================================================================

/// Get the benchmark queue.
///
/// The `items` list is paginated (`page`/`per_page`, default 50) and
/// optionally status-filtered (`status`, exact SCREAMING_CASE match);
/// the per-status counts stay GLOBAL (computed over all items, not the
/// filtered set).
pub async fn get_queue(
    Extension(state): Extension<AppState>,
    Query(params): Query<QueryParam>,
) -> Json<QueueResponse> {
    let items = state.service.get_queue_items();
    let pending = items
        .iter()
        .filter(|i| i.status == QueueItemStatus::PENDING)
        .count();
    let running = items
        .iter()
        .filter(|i| i.status == QueueItemStatus::RUNNING)
        .count();
    let grading = items
        .iter()
        .filter(|i| i.status == QueueItemStatus::GRADING)
        .count();
    let completed = items
        .iter()
        .filter(|i| i.status == QueueItemStatus::COMPLETED)
        .count();
    let failed = items
        .iter()
        .filter(|i| i.status == QueueItemStatus::FAILED)
        .count();
    let cancelled = items
        .iter()
        .filter(|i| i.status == QueueItemStatus::CANCELLED)
        .count();

    // One page of the (optionally filtered) queue, in insertion order.
    let page = paginate_queue(
        &items,
        params.status.as_deref(),
        params.page,
        params.per_page,
    );
    let filtered_items: Vec<HashMap<String, String>> = page.items.iter().map(item_to_map).collect();

    Json(QueueResponse {
        items: filtered_items,
        pending,
        running,
        grading,
        completed,
        failed,
        cancelled,
        active_workers: state.service.get_active_worker_count().await,
        parallelism_limit: state.service.get_parallelism_limit(),
        page: page.page,
        per_page: page.per_page,
        total: page.total,
        total_pages: page.total_pages,
    })
}

/// Schedule a batch of benchmark runs.
/// Execution modes:
/// - "single": exercise param specifies which exercise to run per language
/// - "all": no exercise param — all exercises for selected languages
/// - "quick": special marker — runs a curated list of fast exercises (< 60s each)
/// - "slow": special marker — runs all exercises EXCEPT the quick-bench ones
pub async fn schedule_batch(
    Extension(state): Extension<AppState>,
    FlexibleForm(request): FlexibleForm<ScheduleRequest>,
) -> Json<serde_json::Value> {
    // Resolve exercise parameter based on mode
    let exercise = resolve_exercise_param(&request.mode, &request.exercise);

    // Reference agent ignores model — use "reference" so queue items display
    // correctly and results are saved to the right directory.
    let model = if request.agent == "reference" {
        "reference".to_string()
    } else {
        request.model.clone()
    };

    let items = state.service.schedule_batch_with_retry(
        request.agent.clone(),
        request.languages.clone(),
        model,
        request.thinking_level.clone(),
        exercise,
        request.retry,
    );

    let items_map: Vec<HashMap<String, String>> = items.iter().map(item_to_map).collect();
    let response = serde_json::json!({
        "status": "scheduled",
        "count": items.len(),
        "items": items_map,
    });
    Json(response)
}

/// Resolves the exercise parameter based on execution mode.
fn resolve_exercise_param(mode: &str, exercise: &Option<String>) -> Option<String> {
    match mode {
        "single" => exercise.clone(),
        "quick" => Some("__quick__".to_string()),
        "slow" => Some("__slow__".to_string()),
        _ => None, // "all" mode — no specific exercise
    }
}

/// Cancel a queue item.
pub async fn cancel_queue_item(
    Extension(state): Extension<AppState>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    let success = state.service.cancel_queue_item(&id).await;
    if success {
        Json(serde_json::json!({
            "status": "cancelled",
            "itemId": id,
        }))
    } else {
        Json(serde_json::json!({
            "status": "error",
            "message": "Could not cancel - item not found or already completed",
        }))
    }
}

/// Clear pending items from queue.
pub async fn clear_pending_queue(Extension(state): Extension<AppState>) -> Json<serde_json::Value> {
    state.service.clear_pending_queue();
    Json(serde_json::json!({
        "status": "ok",
        "message": "Pending queue items cleared",
    }))
}

/// Clear completed and cancelled items from the queue.
pub async fn clear_completed_and_cancelled(
    Extension(state): Extension<AppState>,
) -> Json<serde_json::Value> {
    let removed = state.service.clear_completed_and_cancelled();
    Json(serde_json::json!({
        "status": "ok",
        "message": format!("{} completed/cancelled items cleared", removed),
        "removed": removed,
    }))
}

/// Reset the app back to idle: cancel all active sessions and clear the entire
/// queue (pending, running, completed, failed, and cancelled items).
pub async fn clear_all_queue(Extension(state): Extension<AppState>) -> Json<serde_json::Value> {
    let removed = state.service.clear_all().await;
    Json(serde_json::json!({
        "status": "ok",
        "message": format!(
            "Reset complete: {} queue items cleared and all active runs cancelled",
            removed
        ),
        "removed": removed,
    }))
}

/// Retry a failed queue item.
pub async fn retry_queue_item(
    Extension(state): Extension<AppState>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    let result = state.service.retry_queue_item(&id);
    if let Some(new_item) = result {
        Json(serde_json::json!({
            "status": "retried",
            "itemId": new_item.id,
            "message": "Item re-queued for retry",
        }))
    } else {
        Json(serde_json::json!({
            "status": "error",
            "message": "Could not retry - item not found or not in failed state",
        }))
    }
}

/// Re-queue ALL failed queue items (any category). Additive action — no
/// client-side confirm. For QA categories this bypasses the scheduler's
/// any-result skip: it is the queue's own retry path.
pub async fn retry_failed_queue(Extension(state): Extension<AppState>) -> Json<serde_json::Value> {
    let count = state.service.retry_failed_queue_items().len();
    Json(serde_json::json!({
        "status": "retried",
        "count": count,
    }))
}

/// Remove ALL failed queue items from the queue view. Permanent for the
/// queue (result files on disk are untouched); destructive — the dashboard
/// confirms before calling.
pub async fn remove_failed_queue(Extension(state): Extension<AppState>) -> Json<serde_json::Value> {
    let count = state.service.remove_failed_queue_items();
    Json(serde_json::json!({
        "status": "removed",
        "count": count,
    }))
}

/// Helper to convert a queue item to a map.
fn item_to_map(item: &BenchmarkQueueItem) -> HashMap<String, String> {
    let mut map = HashMap::new();
    map.insert("id".to_string(), item.id.clone());
    map.insert("agent_name".to_string(), item.agent_name.clone());
    map.insert("model".to_string(), item.model.clone());
    if let Some(ref tl) = item.thinking_level {
        map.insert("thinking_level".to_string(), tl.clone());
    }
    map.insert("language".to_string(), item.language.clone());
    map.insert("exercise".to_string(), item.exercise.clone());
    map.insert("status".to_string(), item.status.to_string());
    map.insert(
        "session_id".to_string(),
        item.session_id.clone().unwrap_or_default(),
    );
    map.insert("retry".to_string(), item.retry.to_string());
    map
}

// =============================================================================
// Router
// =============================================================================

/// Register queue routes.
pub fn register(app: Router<()>) -> Router<()> {
    app.route("/api/benchmark/queue", get(get_queue))
        .route("/api/benchmark/queue/schedule", post(schedule_batch))
        .route("/api/benchmark/queue/cancel/{id}", post(cancel_queue_item))
        .route("/api/benchmark/queue/clear", post(clear_pending_queue))
        .route(
            "/api/benchmark/queue/clear-terminal",
            post(clear_completed_and_cancelled),
        )
        .route("/api/benchmark/queue/clear-all", post(clear_all_queue))
        .route("/api/benchmark/queue/retry/{id}", post(retry_queue_item))
        .route(
            "/api/benchmark/queue/retry-failed",
            post(retry_failed_queue),
        )
        .route(
            "/api/benchmark/queue/remove-failed",
            post(remove_failed_queue),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::Metrics;
    use crate::models::queue::BenchmarkQueue;
    use crate::services::benchmark_executor::{BenchmarkExecutor, ExecutorConfig};
    use crate::services::{
        BenchmarkService, QueueConfig, QueueProcessor, ResultService, SessionManager,
    };
    use axum::extract::Query;
    use benchmark_core::exercise_runner::ExerciseRunner;
    use benchmark_types::config::Config;
    use std::fs;
    use std::sync::Arc;

    #[derive(Debug, Deserialize)]
    struct DaysReq {
        #[serde(default, deserialize_with = "deserialize_vec_u32")]
        days: Vec<u32>,
    }

    #[derive(Debug, Deserialize)]
    struct LangsReq {
        #[serde(default, deserialize_with = "deserialize_vec_string")]
        langs: Vec<String>,
    }

    fn parse_days(ser: &str) -> Vec<u32> {
        // Mimic FlexibleForm: repeated keys -> JSON array string of raw values.
        let mut pairs: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for pair in ser.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                pairs.entry(k.to_string()).or_default().push(v.to_string());
            }
        }
        let mut flattened: Vec<(String, String)> = Vec::new();
        for (k, vals) in pairs.into_iter() {
            if vals.len() == 1 {
                flattened.push((k, vals[0].clone()));
            } else {
                flattened.push((k, serde_json::to_string(&vals).unwrap()));
            }
        }
        let ser = serde_urlencoded::to_string(&flattened).unwrap();
        let req: DaysReq = serde_urlencoded::from_str(&ser).unwrap();
        req.days
    }

    #[test]
    fn repeated_days_parse_as_u32() {
        assert_eq!(parse_days("days=1&days=2&days=3"), vec![1, 2, 3]);
    }

    #[test]
    fn single_day_parses_as_one_element() {
        assert_eq!(parse_days("days=7"), vec![7]);
    }

    #[test]
    fn empty_days_is_empty_vec() {
        assert_eq!(parse_days("agent=pi"), Vec::<u32>::new());
    }

    #[test]
    fn string_elements_still_work_for_string_vectors() {
        // The generic helper must remain compatible with Vec<String>.
        let ser = "langs=java&langs=python";
        let mut pairs: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for pair in ser.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                pairs.entry(k.to_string()).or_default().push(v.to_string());
            }
        }
        let mut flattened: Vec<(String, String)> = Vec::new();
        for (k, vals) in pairs.into_iter() {
            flattened.push((k, serde_json::to_string(&vals).unwrap()));
        }
        let ser = serde_urlencoded::to_string(&flattened).unwrap();
        let req: LangsReq = serde_urlencoded::from_str(&ser).unwrap();
        assert_eq!(req.langs, vec!["java".to_string(), "python".to_string()]);
    }

    // =========================================================================
    // Pagination helper (shared by the API and the dashboard)
    // =========================================================================

    fn item_with_status(exercise: &str, status: QueueItemStatus) -> BenchmarkQueueItem {
        let mut item = BenchmarkQueueItem::new(
            "pi".to_string(),
            "m".to_string(),
            None,
            "python".to_string(),
            exercise.to_string(),
            false,
        );
        item.status = status;
        item
    }

    fn items(n: usize) -> Vec<BenchmarkQueueItem> {
        (0..n)
            .map(|i| item_with_status(&format!("item-{i}"), QueueItemStatus::PENDING))
            .collect()
    }

    fn exercises(page: &PaginatedQueue) -> Vec<&str> {
        page.items.iter().map(|i| i.exercise.as_str()).collect()
    }

    /// Absent params: page 1 of 50, `total`/`total_pages` over the whole set.
    #[test]
    fn paginate_queue_defaults_to_page_one_of_fifty() {
        let items = items(120);
        let page = paginate_queue(&items, None, None, None);
        assert_eq!(page.page, 1);
        assert_eq!(page.per_page, 50);
        assert_eq!(page.total, 120);
        assert_eq!(page.total_pages, 3);
        assert_eq!(page.items.len(), 50);
        assert_eq!(exercises(&page)[0], "item-0");
        assert_eq!(exercises(&page)[49], "item-49");
    }

    /// Page clamping: absent/0 → 1; beyond the last page → the last page;
    /// an in-range page slices as requested.
    #[test]
    fn paginate_queue_clamps_page_to_bounds() {
        let items = items(10);
        assert_eq!(paginate_queue(&items, None, None, Some(3)).page, 1);
        assert_eq!(paginate_queue(&items, None, Some(0), Some(3)).page, 1);
        // 10 items of 3 per page → 4 pages; page 99 clamps to 4.
        assert_eq!(paginate_queue(&items, None, Some(99), Some(3)).page, 4);
        let second = paginate_queue(&items, None, Some(2), Some(3));
        assert_eq!(exercises(&second), vec!["item-3", "item-4", "item-5"]);
        let last = paginate_queue(&items, None, Some(99), Some(3));
        assert_eq!(exercises(&last), vec!["item-9"]);
    }

    /// per_page bounds: absent, below 1, or above 500 → the 50 default;
    /// in-range values pass through (500 itself included).
    #[test]
    fn paginate_queue_bounds_per_page() {
        let items = items(10);
        assert_eq!(paginate_queue(&items, None, None, None).per_page, 50);
        assert_eq!(paginate_queue(&items, None, None, Some(0)).per_page, 50);
        assert_eq!(paginate_queue(&items, None, None, Some(501)).per_page, 50);
        assert_eq!(paginate_queue(&items, None, None, Some(3)).per_page, 3);
        assert_eq!(paginate_queue(&items, None, None, Some(500)).per_page, 500);
    }

    /// The filter applies FIRST, then the filtered set is paged; an unknown
    /// status value is silently ignored (no filter, all items), as is an
    /// absent one. The match is the exact SCREAMING_CASE wire format.
    #[test]
    fn paginate_queue_filters_before_paging() {
        let mut items = items(10);
        for idx in [2, 5, 7] {
            items[idx].status = QueueItemStatus::FAILED;
        }
        // 3 failed items, 2 per page, page 2 → the third failed item only.
        let page = paginate_queue(&items, Some("FAILED"), Some(2), Some(2));
        assert_eq!(page.total, 3);
        assert_eq!(page.total_pages, 2);
        assert_eq!(exercises(&page), vec!["item-7"]);

        assert_eq!(
            paginate_queue(&items, Some("BOGUS"), None, None).total,
            10,
            "unknown status → no filter"
        );
        assert_eq!(paginate_queue(&items, None, None, None).total, 10);
        assert_eq!(
            paginate_queue(&items, Some("failed"), None, None).total,
            10,
            "lowercase is an unknown value, not a match"
        );
    }

    /// An empty queue: no items, zero totals, page echoes 1 whatever was
    /// requested.
    #[test]
    fn paginate_queue_empty_queue() {
        let page = paginate_queue(&[], None, Some(5), Some(25));
        assert!(page.items.is_empty());
        assert_eq!(page.total, 0);
        assert_eq!(page.total_pages, 0);
        assert_eq!(page.page, 1);
        assert_eq!(page.per_page, 25);
    }

    /// Queue-insertion order is preserved — never re-sorted — across pages.
    #[test]
    fn paginate_queue_preserves_insertion_order() {
        let items = items(7);
        let all = paginate_queue(&items, None, None, Some(50));
        assert_eq!(
            exercises(&all),
            vec!["item-0", "item-1", "item-2", "item-3", "item-4", "item-5", "item-6"]
        );
        let second = paginate_queue(&items, None, Some(2), Some(5));
        assert_eq!(exercises(&second), vec!["item-5", "item-6"]);
    }

    /// Unparsable/negative `page`/`per_page` values deserialize to `None`
    /// (silent clamping) instead of rejecting the request; valid values and
    /// the absent case still parse.
    #[test]
    fn query_params_clamp_unparsable_page_values_silently() {
        let parsed: QueryParam =
            serde_urlencoded::from_str("status=FAILED&page=abc&per_page=-3").unwrap();
        assert_eq!(parsed.status.as_deref(), Some("FAILED"));
        assert_eq!(parsed.page, None);
        assert_eq!(parsed.per_page, None);

        let parsed: QueryParam = serde_urlencoded::from_str("page=2&per_page=25").unwrap();
        assert_eq!(parsed.page, Some(2));
        assert_eq!(parsed.per_page, Some(25));

        let parsed: QueryParam = serde_urlencoded::from_str("").unwrap();
        assert_eq!(parsed.status, None);
        assert_eq!(parsed.page, None);
        assert_eq!(parsed.per_page, None);
    }

    // =========================================================================
    // Endpoints (the hermetic service pattern from benchmark_service.rs tests)
    // =========================================================================

    /// A BenchmarkService whose executor is hermetic: the config names an
    /// unreachable endpoint and results are redirected into a temp dir.
    async fn test_state() -> (AppState, tempfile::TempDir) {
        let results = tempfile::tempdir().expect("tempdir");
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("config.yaml");
        fs::write(
            &config_path,
            "inference_endpoint: \"http://127.0.0.1:9/v1\"\n",
        )
        .unwrap();
        let executor = BenchmarkExecutor::new(ExecutorConfig {
            config_path: config_path.to_str().unwrap().to_string(),
            results_dir_override: Some(results.path().to_path_buf()),
            web_port: 0,
        })
        .await
        .expect("hermetic executor construction");
        let result_service = ResultService::empty(results.path().to_path_buf());
        let queue_processor = QueueProcessor::new(
            SessionManager::new(),
            result_service.clone(),
            Arc::new(executor),
            ExerciseRunner::new(Arc::new(Config::default())),
            QueueConfig { parallelism: 1 },
        );
        let service = BenchmarkService::new(
            SessionManager::new(),
            queue_processor,
            result_service,
            ExerciseRunner::new(Arc::new(Config::default())),
        );
        let state = AppState {
            service,
            shutdown_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            metrics: Metrics::new(),
        };
        (state, results)
    }

    /// A plain PENDING item added to the queue; returns its id.
    fn add_pending(queue: &BenchmarkQueue, exercise: &str) -> String {
        let item = BenchmarkQueueItem::new(
            "pi".to_string(),
            "m".to_string(),
            None,
            "python".to_string(),
            exercise.to_string(),
            false,
        );
        let id = item.id.clone();
        queue.add(item);
        id
    }

    /// A FAILED item: queued, dispatched (RUNNING), then failed — the state
    /// a real run leaves behind. Returns its id.
    fn add_failed(queue: &BenchmarkQueue, exercise: &str) -> String {
        let id = add_pending(queue, exercise);
        queue.poll_by_id(&id).expect("item dispatched");
        queue.fail_current(&id);
        id
    }

    /// `GET /api/benchmark/queue` with no params now returns page 1 of 50
    /// (the deliberate default change) with the additive pagination keys;
    /// the per-status counts stay global, and the explicit status+page
    /// params filter-then-page.
    #[tokio::test]
    async fn get_queue_defaults_to_page_one_of_fifty_with_pagination_keys() {
        let (state, _results) = test_state().await;
        let queue_processor = state.service.get_queue_processor();
        let queue = queue_processor.queue();
        for i in 0..60 {
            add_pending(queue, &format!("item-{i}"));
        }

        let Json(body) = get_queue(
            Extension(state.clone()),
            Query(QueryParam {
                status: None,
                page: None,
                per_page: None,
            }),
        )
        .await;
        assert_eq!(body.items.len(), 50, "the default page size");
        assert_eq!(body.page, 1);
        assert_eq!(body.per_page, 50);
        assert_eq!(body.total, 60);
        assert_eq!(body.total_pages, 2);
        // The existing keys are unchanged (the contract is additive).
        assert_eq!(body.pending, 60);
        assert_eq!(body.running, 0);
        assert_eq!(body.active_workers, 0, "no worker was started");
        assert_eq!(body.parallelism_limit, 1);

        // Explicit params: filter first, then page the filtered set.
        let Json(body) = get_queue(
            Extension(state),
            Query(QueryParam {
                status: Some("PENDING".to_string()),
                page: Some(2),
                per_page: Some(25),
            }),
        )
        .await;
        assert_eq!(body.items.len(), 25);
        assert_eq!(body.page, 2);
        assert_eq!(body.per_page, 25);
        assert_eq!(body.total, 60);
        assert_eq!(body.total_pages, 3);
    }

    /// `POST /api/benchmark/queue/retry-failed` re-queues every failed item
    /// regardless of category and reports the count; non-failed items are
    /// untouched and land back in the pending queue.
    #[tokio::test]
    async fn retry_failed_endpoint_requeues_every_failed_item() {
        let (state, _results) = test_state().await;
        let queue_processor = state.service.get_queue_processor();
        let queue = queue_processor.queue();
        let pending_id = add_pending(queue, "pending-1");
        let failed_1 = add_failed(queue, "failed-1");
        let failed_2 = add_failed(queue, "failed-2");

        let Json(body) = retry_failed_queue(Extension(state.clone())).await;
        assert_eq!(body["status"], "retried");
        assert_eq!(body["count"], 2);

        let items = state.service.get_queue_items();
        let by_exercise: std::collections::HashMap<&str, QueueItemStatus> = items
            .iter()
            .map(|i| (i.exercise.as_str(), i.status))
            .collect();
        assert_eq!(by_exercise["failed-1"], QueueItemStatus::PENDING);
        assert_eq!(by_exercise["failed-2"], QueueItemStatus::PENDING);
        assert_eq!(by_exercise["pending-1"], QueueItemStatus::PENDING);
        assert_eq!(items.len(), 3, "nothing was removed");
        // The re-queued items are dispatchable again.
        let pending = queue.get_pending_items();
        assert!(pending.iter().any(|i| i.id == failed_1));
        assert!(pending.iter().any(|i| i.id == failed_2));
        assert!(pending.iter().any(|i| i.id == pending_id));
    }

    /// `POST /api/benchmark/queue/remove-failed` removes every failed item
    /// from the queue view and reports the count; the rest survives.
    #[tokio::test]
    async fn remove_failed_endpoint_removes_every_failed_item() {
        let (state, _results) = test_state().await;
        let queue_processor = state.service.get_queue_processor();
        let queue = queue_processor.queue();
        add_pending(queue, "pending-1");
        add_failed(queue, "failed-1");
        add_failed(queue, "failed-2");

        let Json(body) = remove_failed_queue(Extension(state.clone())).await;
        assert_eq!(body["status"], "removed");
        assert_eq!(body["count"], 2);

        let items = state.service.get_queue_items();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].exercise, "pending-1");
        assert_eq!(items[0].status, QueueItemStatus::PENDING);
    }

    /// Both bulk endpoints are safe no-ops reporting zero on an empty queue.
    #[tokio::test]
    async fn bulk_failed_endpoints_report_zero_on_an_empty_queue() {
        let (state, _results) = test_state().await;
        let Json(body) = retry_failed_queue(Extension(state.clone())).await;
        assert_eq!(body["status"], "retried");
        assert_eq!(body["count"], 0);
        let Json(body) = remove_failed_queue(Extension(state)).await;
        assert_eq!(body["status"], "removed");
        assert_eq!(body["count"], 0);
    }

    /// The new bulk routes must register without colliding with the existing
    /// `retry/{id}` path pattern — axum panics on an overlapping route at
    /// construction, so simply building the router proves the registration.
    #[test]
    fn register_does_not_collide_with_existing_routes() {
        let app = register(Router::new());
        // A Router that built without panicking is a Router with distinct
        // route patterns; nothing else to assert here.
        let _ = app;
    }
}
