//! Routes for benchmark-web.
//! All REST API endpoints matching the Java API exactly.

pub mod aime;
pub mod aoc;
pub mod benchmark;
pub mod compare;
pub mod exercise;
pub mod mmlu;
pub mod mmlupro;
pub mod qa;
pub mod queue;
pub mod result;
pub mod results;
pub mod scoring;
pub mod sweb;

use crate::assets::Templates;
use aime::register as register_aime;
use aoc::register as register_aoc;
use axum::routing::get;
use axum::{Extension, Router};
use benchmark::register as register_benchmark;
use compare::register as register_compare;
use exercise::register as register_exercise;
use mmlu::register as register_mmlu;
use mmlupro::register as register_mmlupro;
use qa::register as register_qa;
use queue::register as register_queue;
use result::register as register_result;
use results::register as register_results;
use scoring::register as register_scoring;
use std::sync::Arc;
use sweb::register as register_sweb;
use tera::Tera;

/// Application state shared across all handlers.
#[derive(Clone)]
pub struct AppState {
    pub service: crate::services::BenchmarkService,
    pub shutdown_flag: Arc<std::sync::atomic::AtomicBool>,
    pub metrics: crate::metrics::Metrics,
}

/// Shared Tera template engine.
#[derive(Clone)]
pub struct TemplateEngine {
    pub tera: Arc<Tera>,
}

impl TemplateEngine {
    /// Build the shared template engine.
    ///
    /// Templates are compiled into the binary. Setting `TEMPLATES_DIR` loads them from a
    /// directory instead, which is what makes template edits visible without a rebuild.
    pub fn new() -> Result<Self, tera::Error> {
        match std::env::var("TEMPLATES_DIR") {
            Ok(dir) => Self::from_dir(&dir),
            Err(_) => Self::from_embedded(),
        }
    }

    /// Build from the templates embedded in the binary — the production path.
    pub fn from_embedded() -> Result<Self, tera::Error> {
        let mut sources: Vec<(String, String)> = Vec::new();
        for name in Templates::iter() {
            let file = Templates::get(name.as_ref()).expect("iter() yields only embedded entries");
            let source = std::str::from_utf8(&file.data)
                .map_err(|e| tera::Error::msg(format!("template {name} is not valid UTF-8: {e}")))?
                .to_owned();
            sources.push((name.into_owned(), source));
        }

        // Register every name before any template is compiled. `add_raw_template`
        // resolves `{% extends %}` immediately, so adding `compare.tera` before
        // `layout.tera` would fail on the inheritance; this bulk form defers it.
        let templates: Vec<(&str, &str)> = sources
            .iter()
            .map(|(name, source)| (name.as_str(), source.as_str()))
            .collect();
        let mut tera = Tera::default();
        tera.add_raw_templates(templates)?;

        Ok(Self::finish(tera))
    }

    /// Build from a directory on disk (`TEMPLATES_DIR`), for development.
    pub fn from_dir(dir: &str) -> Result<Self, tera::Error> {
        let tera = Tera::new(&format!("{dir}/**/*.tera"))?;
        Ok(Self::finish(tera))
    }

    /// Register the custom filters and wrap the engine for sharing.
    fn finish(mut tera: Tera) -> Self {
        // Add custom filter for formatting large numbers with K/M/G suffixes
        tera.register_filter(
            "format_number",
            |value: &tera::Value,
             _args: &std::collections::HashMap<String, tera::Value>|
             -> tera::Result<tera::Value> {
                let num = match value {
                    tera::Value::Number(n) => {
                        if let Some(i) = n.as_i64() {
                            i
                        } else if let Some(f) = n.as_f64() {
                            f as i64
                        } else {
                            return Ok(tera::Value::String("0".to_string()));
                        }
                    }
                    tera::Value::String(s) => s.parse::<i64>().unwrap_or(0),
                    _ => 0,
                };

                let abs = num.unsigned_abs();
                let formatted = if abs >= 1_000_000_000 {
                    format!("{:.1}G", num as f64 / 1_000_000_000.0)
                } else if abs >= 1_000_000 {
                    format!("{:.1}M", num as f64 / 1_000_000.0)
                } else if abs >= 1_000 {
                    format!("{:.1}K", num as f64 / 1_000.0)
                } else {
                    num.to_string()
                };

                Ok(tera::Value::String(formatted))
            },
        );

        Self {
            tera: Arc::new(tera),
        }
    }

    pub fn render(&self, template: &str, context: &tera::Context) -> String {
        match self.tera.render(template, context) {
            Ok(html) => html,
            Err(e) => {
                tracing::error!("Template rendering error in '{}': {}", template, e);
                "<h1>Internal Server Error</h1><p>Something went wrong. Please try again later.</p>"
                    .to_string()
            }
        }
    }
}

/// Build the complete router with all routes.
/// Uses Extension<AppState> layer to pass state to handlers.
pub fn build_router(state: AppState, templates: TemplateEngine) -> Router<()> {
    let metrics_state = state.clone();
    Router::new()
        .route(
            "/metrics",
            get(move || {
                let m = metrics_state.metrics.clone();
                async move { m.render() }
            }),
        )
        .merge(register_aoc(Router::new()))
        .merge(register_sweb(Router::new()))
        .merge(register_benchmark(Router::new()))
        .merge(register_compare(Router::new()))
        .merge(register_exercise(Router::new()))
        .merge(register_mmlu(Router::new()))
        .merge(register_mmlupro(Router::new()))
        .merge(register_aime(Router::new()))
        .merge(register_qa(Router::new()))
        .merge(register_queue(Router::new()))
        .merge(register_result(Router::new()))
        .merge(register_results(Router::new()))
        .merge(register_scoring(Router::new()))
        .layer(Extension(state))
        .layer(Extension(templates))
}

/// Build the complete router with all routes, using a provided shutdown flag.
pub fn build_router_with_shutdown(
    service: crate::services::BenchmarkService,
    templates: TemplateEngine,
    shutdown_flag: Arc<std::sync::atomic::AtomicBool>,
) -> Router<()> {
    let state = AppState {
        service,
        shutdown_flag,
        metrics: crate::metrics::Metrics::new(),
    };
    build_router(state, templates)
}

// =============================================================================
// Shared QA schedule validation (issue #44)
// =============================================================================

/// The thinking levels the QA run forms offer — the accepted set for the
/// `thinking_level` field of every QA schedule endpoint (GPQA, MMLU,
/// MMLU-Pro, AIME; issue #44).
///
/// The set is the serving side's `reasoning_effort` vocabulary plus its
/// `off` alias (the endpoint maps `off` → `none`). It is deliberately
/// STRICT — no `min`/`med`/`max`-style aliases (which
/// `ThinkingLevel::parse` accepts for the agent path), no case folding — so
/// a hand-crafted payload cannot smuggle in a level the forms do not offer.
/// The agent path's vocabulary stays separate: this is the QA forms'
/// selector, and the run-form wiring is the contract.
pub const QA_THINKING_LEVELS: [&str; 6] = ["off", "minimal", "low", "medium", "high", "xhigh"];

/// Validate a QA schedule's `thinking_level` form field.
///
/// Blank (or absent) → `None`: the run carries no level, the queue item's
/// `thinking_level` stays `null`, and the inference request body stays
/// byte-identical to a run from before the field existed. One of
/// [`QA_THINKING_LEVELS`] (trimmed) → `Some(level)`: the level is passed
/// through VERBATIM down to the request body — the serving side does the
/// alias handling (e.g. `off` → `none`). Anything else → a user-facing
/// error naming the field and the accepted values; the QA schedule routes
/// answer it with HTTP 400 (the other schedule fields keep the historical
/// 200 + error-JSON shape). Route validation is the guard: a level is never
/// silently dropped on the way to the endpoint.
pub fn validate_qa_thinking_level(raw: Option<&str>) -> Result<Option<String>, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(text) if QA_THINKING_LEVELS.contains(&text) => Ok(Some(text.to_string())),
        Some(text) => Err(format!(
            "thinking_level must be one of {}, or blank for the model/endpoint default \u{2014} \
             got {text:?}",
            QA_THINKING_LEVELS.join(", ")
        )),
    }
}

#[cfg(test)]
mod qa_thinking_level_tests {
    use super::validate_qa_thinking_level;

    /// Blank (or absent) is the byte-identical default: the run carries no
    /// level and the request body stays exactly what it was before the field
    /// existed.
    #[test]
    fn blank_or_absent_is_none() {
        assert_eq!(validate_qa_thinking_level(None).unwrap(), None);
        assert_eq!(validate_qa_thinking_level(Some("")).unwrap(), None);
        assert_eq!(validate_qa_thinking_level(Some("   ")).unwrap(), None);
    }

    /// Every accepted level passes through verbatim, trimmed — the form
    /// sends it, the endpoint aliases it.
    #[test]
    fn accepted_levels_pass_through_trimmed() {
        for level in ["off", "minimal", "low", "medium", "high", "xhigh"] {
            assert_eq!(
                validate_qa_thinking_level(Some(level)).unwrap(),
                Some(level.to_string()),
                "{level} passes through"
            );
            assert_eq!(
                validate_qa_thinking_level(Some(&format!(" {level} "))).unwrap(),
                Some(level.to_string()),
                "the value trims, as the other form fields do"
            );
        }
    }

    /// Anything else is a user-facing error naming the field AND every
    /// accepted value. The set is exact: no `min`/`med`/`max`-style aliases,
    /// no case folding — the forms offer exactly these six.
    #[test]
    fn invalid_values_name_the_field_and_the_accepted_values() {
        for bad in ["bogus", "MEDIUM", "Max", "min", "med", "hi", "maximum", "2"] {
            let err = validate_qa_thinking_level(Some(bad)).unwrap_err();
            assert!(
                err.contains("thinking_level"),
                "names the field for {bad:?}: {err}"
            );
            for level in ["off", "minimal", "low", "medium", "high", "xhigh"] {
                assert!(err.contains(level), "names {level} for {bad:?}: {err}");
            }
        }
    }
}
