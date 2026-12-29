//! Per-model capability metadata from the inference endpoint.
//!
//! llama-swap forwards each model's `metadata` block from its config under
//! `meta.llamaswap` in the `GET /v1/models` listing — including `reasoning` and
//! `reasoning_effort_levels`, which say whether the model reasons and which effort
//! levels its backend actually distinguishes. pi's generic `openai-completions`
//! path has no runtime discovery (its `llama.cpp` extension does capability
//! mapping, but only for llama.cpp router-mode servers, which llama-swap is not),
//! so the benchmark reads the metadata here and translates it into the static pi
//! model config that [`PiAgent::create_models_json`] writes.
//!
//! [`PiAgent::create_models_json`]: crate::agent::PiAgent

use serde_json::Value;
use std::time::Duration;
use tracing::debug;

/// What an endpoint declares about one model's reasoning support, read from
/// `meta.llamaswap` in its `GET /v1/models` listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCaps {
    /// `meta.llamaswap.reasoning`: whether the model reasons at all.
    pub reasoning: bool,
    /// `meta.llamaswap.reasoning_effort_levels`: the effort levels the backend
    /// distinguishes (e.g. `["none", "low", "high", "xhigh"]`), in server order.
    pub reasoning_effort_levels: Vec<String>,
}

/// How long one capabilities request may hang before it counts as "no answer".
/// Same budget as the load gate's status checks: a wedged endpoint must not stall
/// the run, and a missing answer falls back to the built-in reasoning registry, so
/// the worst case is the exercise losing its metadata, not its start.
const CAPS_TIMEOUT: Duration = Duration::from_secs(5);

/// Fetch `GET {endpoint}/models` and read the capability metadata the endpoint
/// declares for `model`.
///
/// `endpoint` is the host-side OpenAI-compatible base URL with `/v1` included —
/// the same value [`ModelLoadGate`] uses. It is *not* the container-facing
/// `OPENAI_BASE_URL`, which names the endpoint from inside the sandbox
/// (`host.docker.internal` on a local Docker host) and may not resolve here.
///
/// Never fails: `None` on an unreachable endpoint, a non-JSON body, an unknown
/// model or absent metadata, and the caller falls back to the built-in reasoning
/// registry.
///
/// [`ModelLoadGate`]: crate::model_load::ModelLoadGate
pub async fn fetch_model_caps(
    endpoint: &str,
    api_key: Option<&str>,
    model: &str,
) -> Option<ModelCaps> {
    let url = format!("{}/models", endpoint.trim_end_matches('/'));
    let client = reqwest::Client::new();
    let mut request = client.get(&url).timeout(CAPS_TIMEOUT);
    if let Some(key) = api_key.map(str::trim).filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }

    let body: Value = match request.send().await {
        Ok(response) if response.status().is_success() => match response.json().await {
            Ok(body) => body,
            Err(e) => {
                debug!("{url} answered with an unreadable body: {e}");
                return None;
            }
        },
        Ok(response) => {
            debug!("{url} answered {}", response.status().as_u16());
            return None;
        }
        Err(e) => {
            debug!("{url} did not answer: {e}");
            return None;
        }
    };

    let caps = parse_model_caps(&body, model);
    match &caps {
        Some(caps) => debug!(
            "{url} declares for {model}: reasoning={}, levels={:?}",
            caps.reasoning, caps.reasoning_effort_levels
        ),
        None => debug!("{url} declares no capability metadata for {model}"),
    }
    caps
}

/// Pull `meta.llamaswap.{reasoning, reasoning_effort_levels}` for `model` out of
/// a `GET /v1/models` body. Pure, so tests can feed it real llama-swap listings.
///
/// `reasoning` must be present and boolean — its absence means the endpoint says
/// nothing about reasoning and the caller falls back to the registry. Levels that
/// are not strings are dropped; a model with `reasoning: true` and no usable
/// levels is reported with an empty list and rejected by the derivation, not here.
pub fn parse_model_caps(body: &Value, model: &str) -> Option<ModelCaps> {
    let record = body
        .get("data")
        .and_then(Value::as_array)?
        .iter()
        .find(|record| record.get("id").and_then(Value::as_str) == Some(model))?;
    let meta = record.get("meta")?.get("llamaswap")?;
    let reasoning = meta.get("reasoning")?.as_bool()?;
    let reasoning_effort_levels = meta
        .get("reasoning_effort_levels")
        .and_then(Value::as_array)
        .map(|levels| {
            levels
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Some(ModelCaps {
        reasoning,
        reasoning_effort_levels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The shape llama-swap writes for a model whose config carries the
    /// `reasoning` / `reasoning_effort_levels` metadata block.
    fn listing() -> Value {
        json!({
            "object": "list",
            "data": [
                {
                    "id": "unrelated-model",
                    "object": "model",
                    "owned_by": "llama-swap"
                },
                {
                    "id": "splash-qwen4-35b",
                    "object": "model",
                    "owned_by": "llama-swap",
                    "meta": {
                        "llamaswap": {
                            "type": "model",
                            "aliases": ["splash-qwen4-35b-16k"],
                            "max_tokens": "262144",
                            "reasoning": true,
                            "reasoning_effort_levels": ["none", "low", "high", "xhigh"]
                        }
                    }
                }
            ]
        })
    }

    #[test]
    fn parses_the_real_llama_swap_shape() {
        let caps = parse_model_caps(&listing(), "splash-qwen4-35b").expect("caps");
        assert!(caps.reasoning);
        assert_eq!(
            caps.reasoning_effort_levels,
            vec!["none", "low", "high", "xhigh"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn unknown_model_is_none() {
        assert!(parse_model_caps(&listing(), "no-such-model").is_none());
    }

    #[test]
    fn missing_metadata_is_none() {
        // A server that is not llama-swap (or a model without the metadata block)
        // answers the same request without `meta` — the caller falls back.
        let body = json!({ "data": [{ "id": "gpt-4o", "object": "model" }] });
        assert!(parse_model_caps(&body, "gpt-4o").is_none());
    }

    #[test]
    fn missing_reasoning_field_is_none() {
        // `meta.llamaswap` present but no `reasoning` key: the endpoint declares
        // nothing about reasoning, which is "absent", not "false".
        let body = json!({
            "data": [{
                "id": "m",
                "meta": { "llamaswap": { "type": "model", "max_tokens": "8192" } }
            }]
        });
        assert!(parse_model_caps(&body, "m").is_none());
    }

    #[test]
    fn reasoning_false_is_reported_not_dropped() {
        let body = json!({
            "data": [{
                "id": "m",
                "meta": { "llamaswap": { "reasoning": false } }
            }]
        });
        let caps = parse_model_caps(&body, "m").expect("caps");
        assert!(!caps.reasoning);
        assert!(caps.reasoning_effort_levels.is_empty());
    }

    #[test]
    fn non_string_and_missing_levels_degrade_gracefully() {
        let body = json!({
            "data": [{
                "id": "m",
                "meta": { "llamaswap": {
                    "reasoning": true,
                    "reasoning_effort_levels": ["none", 42, "high", null]
                } }
            }]
        });
        let caps = parse_model_caps(&body, "m").expect("caps");
        assert_eq!(caps.reasoning_effort_levels, vec!["none", "high"]);

        let body = json!({
            "data": [{ "id": "m", "meta": { "llamaswap": { "reasoning": true } } }]
        });
        let caps = parse_model_caps(&body, "m").expect("caps");
        assert!(caps.reasoning);
        assert!(caps.reasoning_effort_levels.is_empty());
    }
}
