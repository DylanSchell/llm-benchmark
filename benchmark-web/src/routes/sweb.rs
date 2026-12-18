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

    let items = state.service.schedule_sweb(
        request.agent.clone(),
        request.instances.clone(),
        model,
        request.thinking_level.clone(),
        request.retry,
    );

    let items_map: Vec<HashMap<String, String>> = items.iter().map(sweb_item_to_map).collect();
    Json(serde_json::json!({
        "status": "scheduled",
        "count": items.len(),
        "items": items_map,
    }))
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
