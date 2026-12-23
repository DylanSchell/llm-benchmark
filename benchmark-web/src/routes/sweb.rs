//! SWE-bench Lite routes.
//!
//! A dedicated, category-isolated set of endpoints for the SWE-bench Lite
//! benchmark: the run form, instance listing, and SWE scheduling.

use super::queue::{deserialize_vec_string, FlexibleForm};
use super::AppState;
use axum::routing::{get, post};
use axum::Extension;
use axum::Json;
use axum::Router;
use benchmark_types::sweb_source::SwebSource;
use serde::Deserialize;
use std::collections::HashMap;

// =============================================================================
// Handlers
// =============================================================================

/// SWE-bench Lite run form page.
pub async fn run_sweb_form(
    Extension(state): Extension<AppState>,
    Extension(templates): Extension<super::TemplateEngine>,
) -> impl axum::response::IntoResponse {
    let models = state.service.fetch_models().await.unwrap_or_default();
    let instances = benchmark_sweb::EmbeddedSource::new().instance_ids();
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Run SWE-bench Lite Benchmark");
    ctx.insert("models", &models);
    ctx.insert("instances", &instances);
    axum::response::Html(templates.render("run-sweb.tera", &ctx))
}

/// List the SWE-bench Lite instance ids.
pub async fn get_sweb_instances() -> Json<Vec<String>> {
    Json(benchmark_sweb::EmbeddedSource::new().instance_ids())
}

/// Schedule a SWE-bench Lite benchmark run.
///
/// One queue item per selected instance (sequential execution), all with
/// `category = Sweb` and `language = python`.
pub async fn schedule_sweb(
    Extension(state): Extension<AppState>,
    FlexibleForm(request): FlexibleForm<ScheduleSwebRequest>,
) -> Json<serde_json::Value> {
    let model = if request.agent == "reference" {
        "reference".to_string()
    } else {
        request.model.clone()
    };

    if request.instances.is_empty() {
        return Json(serde_json::json!({
            "status": "error",
            "error": "at least one instance must be selected",
        }));
    }

    let limit = match validate_limit(request.limit.as_deref()) {
        Ok(limit) => limit,
        Err(error) => {
            return Json(serde_json::json!({
                "status": "error",
                "error": error,
            }))
        }
    };

    // Apply the optional batch-size limit: the first N checked instances in
    // submitted order. A limit larger than the selection clamps to whatever
    // was checked — that is not an error.
    let selected = apply_limit(&request.instances, limit);

    let items = state.service.schedule_sweb(
        request.agent.clone(),
        selected,
        model,
        request.thinking_level.clone(),
        request.retry,
    );

    let items_map: Vec<HashMap<String, String>> = items.iter().map(sweb_item_to_map).collect();
    Json(serde_json::json!({
        "status": "scheduled",
        "count": items.len(),
        // The validated batch-size limit in effect (null = all checked).
        "limit": limit,
        "items": items_map,
    }))
}

/// Validate the optional batch-size limit form field. Blank (or absent)
/// means no limit; anything else must be a positive integer. The `Err`
/// string is user-facing (shown by the run form as-is), so every message
/// names the field and the accepted values.
fn validate_limit(raw: Option<&str>) -> Result<Option<usize>, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(text) => match text.parse::<usize>() {
            Ok(n) if n >= 1 => Ok(Some(n)),
            _ => Err(
                "limit must be a whole number of at least 1 (e.g. 5), or blank to run all \
                 checked instances"
                    .to_string(),
            ),
        },
    }
}

/// Apply the batch-size limit: the first `limit` instances in submitted
/// order. `None` (or a limit at or above the selection length) keeps every
/// instance; a limit above the length clamps rather than errors — the queue
/// then contains whatever was checked.
fn apply_limit(instances: &[String], limit: Option<usize>) -> Vec<String> {
    match limit {
        Some(n) => instances
            .iter()
            .take(n.min(instances.len()))
            .cloned()
            .collect(),
        None => instances.to_vec(),
    }
}

/// Map a SWE-bench queue item to a simple serializable shape.
fn sweb_item_to_map(
    item: &crate::models::queue_item::BenchmarkQueueItem,
) -> HashMap<String, String> {
    let mut m = HashMap::new();
    m.insert("id".to_string(), item.id.clone());
    m.insert("agent".to_string(), item.agent_name.clone());
    m.insert("model".to_string(), item.model.clone());
    m.insert("exercise".to_string(), item.exercise.clone());
    m.insert("status".to_string(), item.status.to_string());
    m.insert("category".to_string(), item.category.to_string());
    m
}

// =============================================================================
// Request types
// =============================================================================

#[derive(Debug, Deserialize)]
pub struct ScheduleSwebRequest {
    pub agent: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub thinking_level: Option<String>,
    /// Selected instance ids. Handles repeated form fields, single values, and
    /// JSON array strings (via [`FlexibleForm`]).
    #[serde(default, deserialize_with = "deserialize_vec_string")]
    pub instances: Vec<String>,
    /// Optional batch size: when set, only the FIRST N checked instances (in
    /// form/list order) are submitted, then the existing skip rules apply.
    /// Blank (or absent) submits all checked instances; a value above the
    /// selection length clamps instead of erroring.
    #[serde(default)]
    pub limit: Option<String>,
    #[serde(default)]
    pub retry: bool,
}

// =============================================================================
// Router
// =============================================================================

/// Register SWE-bench routes.
pub fn register(app: Router<()>) -> Router<()> {
    app.route("/run-sweb", get(run_sweb_form))
        .route("/api/sweb/instances", get(get_sweb_instances))
        .route("/api/sweb/queue/schedule", post(schedule_sweb))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Blank or absent limit means no limit; whitespace counts as blank, as
    /// the form sends it.
    #[test]
    fn blank_limit_means_no_limit() {
        assert_eq!(validate_limit(None).unwrap(), None);
        assert_eq!(validate_limit(Some("")).unwrap(), None);
        assert_eq!(validate_limit(Some("   ")).unwrap(), None);
    }

    /// A positive integer is accepted, with surrounding whitespace trimmed.
    #[test]
    fn positive_limit_is_accepted() {
        assert_eq!(validate_limit(Some("5")).unwrap(), Some(5));
        assert_eq!(validate_limit(Some("  5 ")).unwrap(), Some(5));
        assert_eq!(validate_limit(Some("1")).unwrap(), Some(1));
    }

    /// Zero, negative, decimal and unparsable limits are rejected with a
    /// message naming the field.
    #[test]
    fn invalid_limit_is_rejected() {
        for bad in ["0", "abc", "-1", "1.5"] {
            let err = validate_limit(Some(bad)).unwrap_err();
            assert!(
                err.contains("limit"),
                "the message names the field for {bad:?}: {err}"
            );
        }
    }

    fn instances(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    /// No limit keeps every instance in submitted order.
    #[test]
    fn apply_limit_none_keeps_all() {
        let all = instances(&["a", "b", "c"]);
        assert_eq!(apply_limit(&all, None), all);
    }

    /// A limit takes the first N in submitted order.
    #[test]
    fn apply_limit_takes_first_n() {
        let all = instances(&["a", "b", "c", "d"]);
        assert_eq!(apply_limit(&all, Some(2)), instances(&["a", "b"]));
        assert_eq!(apply_limit(&all, Some(1)), instances(&["a"]));
    }

    /// A limit above the selection length clamps instead of erroring — the
    /// queue then contains whatever was checked.
    #[test]
    fn apply_limit_clamps_when_above_length() {
        let all = instances(&["a", "b", "c"]);
        assert_eq!(apply_limit(&all, Some(3)), all);
        assert_eq!(apply_limit(&all, Some(10)), all);
    }

    /// An empty selection stays empty under any limit.
    #[test]
    fn apply_limit_empty_selection_stays_empty() {
        let none: Vec<String> = vec![];
        assert_eq!(apply_limit(&none, None), none);
        assert_eq!(apply_limit(&none, Some(3)), none);
    }
}
