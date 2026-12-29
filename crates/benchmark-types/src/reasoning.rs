//! Reasoning level configuration for LLM models.
//!
//! Different models and backends use different mechanisms to control reasoning depth:
//! - Anthropic (Sonnet/Opus/Haiku): native `--thinking` support in pi
//! - OpenAI o-series (o1/o3-mini/o4): `reasoning_effort` API kwarg (`low`/`medium`/`high`)
//! - DeepSeek-r1: reasoning is baked into the model, no config needed
//! - llama.cpp hosted models: may need custom parameters per model
//!
//! This module provides a unified abstraction: a pi-level `ThinkingLevel` that gets
//! translated into backend-specific configuration via a `ReasoningConfig`.
//!
//! # Registration API
//!
//! Use `ReasoningRegistry::register()` to add model-specific reasoning configs at
//! startup. Lookups support exact model IDs and glob patterns (e.g., `qwen3-*`).
//! More specific patterns take priority over broader ones.
//!
//! ```ignore
//! // Register a config for a specific model
//! ReasoningRegistry::register(
//!     "deepseek-r1-distill-llama-70b",
//!     ReasoningConfig {
//!         mechanism: ReasoningMechanism::NativeReasoning,
//!         level_mapping: None,
//!     },
//! );
//!
//! // Register a config for a family of models via glob pattern
//! ReasoningRegistry::register(
//!     "qwen3-*",
//!     ReasoningConfig {
//!         mechanism: ReasoningMechanism::AnthropicThinking,
//!         level_mapping: Some(ThinkingLevelMapping {
//!             off: Some("off".to_string()),
//!             minimal: None,
//!             low: Some("low".to_string()),
//!             medium: Some("medium".to_string()),
//!             high: Some("high".to_string()),
//!             xhigh: Some("xhigh".to_string()),
//!         }),
//!     },
//! );
//! ```

use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use std::sync::Mutex;

/// Unified thinking level from the benchmark UI.
/// These are pi-native levels that get translated to backend-specific parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    #[default]
    Medium,
    High,
    Xhigh,
}

impl ThinkingLevel {
    /// Parse a thinking level from a string. Returns None for unrecognized values.
    ///
    /// Not named `from_str`: an inherent method of that name shadows [`std::str::FromStr`]
    /// while returning `Option` instead of `Result`.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "off" => Some(Self::Off),
            "minimal" | "min" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" | "med" => Some(Self::Medium),
            "high" | "hi" => Some(Self::High),
            "xhigh" | "maximum" | "max" => Some(Self::Xhigh),
            _ => None,
        }
    }

    /// Check if this level enables any reasoning at all.
    pub fn is_active(&self) -> bool {
        !matches!(self, Self::Off)
    }
}

impl std::fmt::Display for ThinkingLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Off => write!(f, "off"),
            Self::Minimal => write!(f, "minimal"),
            Self::Low => write!(f, "low"),
            Self::Medium => write!(f, "medium"),
            Self::High => write!(f, "high"),
            Self::Xhigh => write!(f, "xhigh"),
        }
    }
}

/// How pi should encode thinking levels for a model.
/// Maps directly to pi's `thinkingFormat` model config option.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum ThinkingFormat {
    /// Default: uses `reasoning_effort` (OpenAI o-series style)
    #[default]
    Openai,
    /// Uses `reasoning: { effort }` (OpenRouter style)
    Openrouter,
    /// Uses `thinking: { type }` plus `reasoning_effort` (DeepSeek style)
    Deepseek,
    /// Uses `reasoning: { enabled }` plus `reasoning_effort` (Together AI style)
    Together,
    /// Uses `enable_thinking` (Zai style)
    Zai,
    /// Uses `enable_thinking` (Qwen style)
    Qwen,
    /// Uses `chat_template_kwargs.enable_thinking` (Qwen chat template style)
    #[serde(rename = "qwen-chat-template")]
    QwenChatTemplate,
}

impl std::fmt::Display for ThinkingFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Openai => write!(f, "openai"),
            Self::Openrouter => write!(f, "openrouter"),
            Self::Deepseek => write!(f, "deepseek"),
            Self::Together => write!(f, "together"),
            Self::Zai => write!(f, "zai"),
            Self::Qwen => write!(f, "qwen"),
            Self::QwenChatTemplate => write!(f, "qwen-chat-template"),
        }
    }
}

/// Whether the provider supports reasoning_effort parameter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatConfig {
    /// Whether to use `system` role instead of `developer` for system prompts
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_developer_role: Option<bool>,
    /// Whether the provider supports reasoning_effort parameter
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_reasoning_effort: Option<bool>,
}

impl Default for CompatConfig {
    fn default() -> Self {
        Self {
            supports_developer_role: None,
            supports_reasoning_effort: Some(true),
        }
    }
}

/// Which reasoning mechanism a model family uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReasoningMechanism {
    /// Anthropic: native thinking level via pi's --thinking flag or model config.
    AnthropicThinking,
    /// OpenAI o-series: reasoning_effort API parameter (low/medium/high).
    OpenAIReasoningEffort,
    /// DeepSeek/r1: reasoning is baked into the model architecture. No config needed.
    NativeReasoning,
    /// llama.cpp / other OpenAI-compatible: uses thinkingFormat for encoding.
    Custom,
}

impl ReasoningMechanism {
    /// Determine the mechanism for a given model name.
    pub fn detect(model_name: &str) -> Self {
        let lower = model_name.to_lowercase();

        // Anthropic models
        if lower.contains("claude")
            || lower.contains("sonnet")
            || lower.contains("opus")
            || lower.contains("haiku")
        {
            return Self::AnthropicThinking;
        }

        // OpenAI o-series reasoning models (o1, o3-mini, o4, etc.)
        if lower.starts_with("o1") || lower.starts_with("o3") || lower.starts_with("o4") {
            return Self::OpenAIReasoningEffort;
        }

        // DeepSeek reasoning models
        if lower.contains("deepseek") && (lower.contains("r1") || lower.contains("chat")) {
            return Self::NativeReasoning;
        }

        // Default: everything else (qwen, llama, custom OpenAI-compatible endpoints)
        Self::Custom
    }
}

/// Configuration that maps pi thinking levels to backend-specific parameters.
/// This is written into models.json so pi knows how to translate a user-selected
/// thinking level into the actual API call parameters for the target model.
///
/// The config is serialized directly into pi's model config format, which uses:
/// - `thinkingFormat`: how to encode thinking (e.g., "qwen" → enable_thinking)
/// - `thinkingLevelMap`: per-level overrides for models with limited support
/// - `compat`: provider compatibility flags
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReasoningConfig {
    /// Which mechanism this model family uses.
    pub mechanism: ReasoningMechanism,

    /// How pi should encode thinking levels for this model.
    /// Maps to pi's `thinkingFormat` option.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_format: Option<ThinkingFormat>,

    /// Per-level overrides for models that don't support all levels.
    /// Keys are pi thinking levels; values are what gets sent to the provider.
    /// Use `null` to mark a level as unsupported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_level_map: Option<ThinkingLevelMap>,

    /// Provider compatibility flags.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compat: Option<CompatConfig>,
}

/// Per-level overrides for a model's thinking support.
/// Maps pi thinking levels to provider-specific values (string or null for unsupported).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThinkingLevelMap {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off: Option<serde_json::Value>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimal: Option<serde_json::Value>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub low: Option<serde_json::Value>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub medium: Option<serde_json::Value>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub high: Option<serde_json::Value>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub xhigh: Option<serde_json::Value>,
}

/// Canonical effort rank shared by pi's thinking levels and the `reasoning_effort`
/// vocabularies of llama.cpp-family servers (splash, LM Studio, …): `none`/`off`
/// disables reasoning, `max` is the ceiling, and the ranks between them are the
/// effort levels those servers spell the same way.
fn effort_rank(level: &str) -> Option<u8> {
    match level.to_ascii_lowercase().as_str() {
        "none" | "off" => Some(0),
        "minimal" | "min" => Some(1),
        "low" => Some(2),
        "medium" | "med" => Some(3),
        "high" | "hi" => Some(4),
        "xhigh" | "maximum" | "max" => Some(5),
        _ => None,
    }
}

/// The declared level whose effort rank is nearest to `want`; equidistant
/// candidates resolve upward, so an above-zero selection never lands below the
/// lowest level the backend actually offers (the ds4/GLM registry precedent).
fn nearest_effort<'a>(pool: &'a [(u8, &'a str)], want: u8) -> &'a str {
    pool.iter()
        .min_by_key(|&(rank, _)| (rank.abs_diff(want), std::cmp::Reverse(rank)))
        .map(|&(_, spelling)| spelling)
        .expect("nearest_effort called on a non-empty pool")
}

// =============================================================================
// Default reasoning configs per model family
// =============================================================================

impl ReasoningConfig {
    /// Get the default reasoning config for a given mechanism.
    pub fn default_for_mechanism(mechanism: &ReasoningMechanism) -> Self {
        match mechanism {
            ReasoningMechanism::AnthropicThinking => {
                // Anthropic: pi handles via --thinking flag, no extra config needed
                Self {
                    mechanism: mechanism.clone(),
                    thinking_format: None,
                    thinking_level_map: None,
                    compat: None,
                }
            }
            ReasoningMechanism::OpenAIReasoningEffort => {
                // OpenAI o-series: reasoning_effort via thinkingFormat=openai (default)
                Self {
                    mechanism: mechanism.clone(),
                    thinking_format: Some(ThinkingFormat::Openai),
                    thinking_level_map: Some(ThinkingLevelMap {
                        off: Some(serde_json::json!("disabled")),
                        minimal: Some(serde_json::json!("low")),
                        low: Some(serde_json::json!("low")),
                        medium: Some(serde_json::json!("medium")),
                        high: Some(serde_json::json!("high")),
                        xhigh: Some(serde_json::json!("high")),
                    }),
                    compat: None,
                }
            }
            ReasoningMechanism::NativeReasoning => {
                // DeepSeek-r1 etc. have baked-in reasoning — no config needed
                Self {
                    mechanism: mechanism.clone(),
                    thinking_format: None,
                    thinking_level_map: None,
                    compat: None,
                }
            }
            ReasoningMechanism::Custom => {
                // llama.cpp / qwen / generic OpenAI-compatible — no defaults
                // Caller should register via ReasoningRegistry
                Self {
                    mechanism: mechanism.clone(),
                    thinking_format: None,
                    thinking_level_map: None,
                    compat: None,
                }
            }
        }
    }

    /// Derive a config from a server-declared list of `reasoning_effort` levels —
    /// llama-swap's `meta.llamaswap.reasoning_effort_levels` — so pi's static
    /// `thinkingLevelMap` offers exactly the levels the backend distinguishes.
    ///
    /// Every pi level maps to the declared level with the nearest effort rank; ties
    /// resolve upward. `off` takes the declared disable level (`none`/`off`) when
    /// present and otherwise the lowest declared level; above-zero levels never map
    /// to a disable level.
    ///
    /// Returns `None` when no declared level normalises or the model declares no
    /// active (non-disable) level at all — the caller falls back to the built-in
    /// registry.
    pub fn from_reasoning_effort_levels(levels: &[String]) -> Option<ReasoningConfig> {
        // Normalise to (rank, spelling) with the backend's own spelling kept; two
        // spellings of one rank keep the alphabetically first, deterministically.
        let mut declared: Vec<(u8, &str)> = levels
            .iter()
            .filter_map(|level| effort_rank(level).map(|rank| (rank, level.as_str())))
            .collect();
        declared.sort_by_key(|&(rank, spelling)| (rank, spelling));
        let mut by_rank: Vec<(u8, &str)> = Vec::new();
        for entry in declared {
            if !by_rank.iter().any(|&(rank, _)| rank == entry.0) {
                by_rank.push(entry);
            }
        }

        // Above-zero selections never map to a disable level, so only ranks >= 1
        // are candidates for them.
        let active: Vec<(u8, &str)> = by_rank
            .iter()
            .copied()
            .filter(|&(rank, _)| rank >= 1)
            .collect();
        if active.is_empty() {
            return None;
        }

        let off = nearest_effort(&by_rank, 0).to_string();
        let minimal = nearest_effort(&active, 1).to_string();
        let low = nearest_effort(&active, 2).to_string();
        let medium = nearest_effort(&active, 3).to_string();
        let high = nearest_effort(&active, 4).to_string();
        let xhigh = nearest_effort(&active, 5).to_string();

        Some(ReasoningConfig {
            mechanism: ReasoningMechanism::Custom,
            // The declared levels are `reasoning_effort` values; pi's default
            // openai format sends exactly that parameter, mapped per level.
            thinking_format: Some(ThinkingFormat::Openai),
            thinking_level_map: Some(ThinkingLevelMap {
                off: Some(serde_json::json!(off)),
                minimal: Some(serde_json::json!(minimal)),
                low: Some(serde_json::json!(low)),
                medium: Some(serde_json::json!(medium)),
                high: Some(serde_json::json!(high)),
                xhigh: Some(serde_json::json!(xhigh)),
            }),
            compat: Some(CompatConfig {
                supports_developer_role: None,
                supports_reasoning_effort: Some(true),
            }),
        })
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_thinking_level_parse() {
        assert_eq!(ThinkingLevel::parse("off"), Some(ThinkingLevel::Off));
        assert_eq!(
            ThinkingLevel::parse("minimal"),
            Some(ThinkingLevel::Minimal)
        );
        assert_eq!(ThinkingLevel::parse("low"), Some(ThinkingLevel::Low));
        assert_eq!(ThinkingLevel::parse("medium"), Some(ThinkingLevel::Medium));
        assert_eq!(ThinkingLevel::parse("high"), Some(ThinkingLevel::High));
        assert_eq!(ThinkingLevel::parse("xhigh"), Some(ThinkingLevel::Xhigh));
        // Case insensitive
        assert_eq!(ThinkingLevel::parse("HIGH"), Some(ThinkingLevel::High));
        assert_eq!(ThinkingLevel::parse("XHIGH"), Some(ThinkingLevel::Xhigh));
        // Aliases
        assert_eq!(ThinkingLevel::parse("min"), Some(ThinkingLevel::Minimal));
        assert_eq!(ThinkingLevel::parse("max"), Some(ThinkingLevel::Xhigh));
    }

    #[test]
    fn test_thinking_level_display() {
        assert_eq!(ThinkingLevel::High.to_string(), "high");
        assert_eq!(ThinkingLevel::Xhigh.to_string(), "xhigh");
    }

    #[test]
    fn test_reasoning_mechanism_detection() {
        assert!(matches!(
            ReasoningMechanism::detect("claude-sonnet-4-20250514"),
            ReasoningMechanism::AnthropicThinking
        ));
        assert!(matches!(
            ReasoningMechanism::detect("o3-mini"),
            ReasoningMechanism::OpenAIReasoningEffort
        ));
        assert!(matches!(
            ReasoningMechanism::detect("o1"),
            ReasoningMechanism::OpenAIReasoningEffort
        ));
        assert!(matches!(
            ReasoningMechanism::detect("deepseek-r1"),
            ReasoningMechanism::NativeReasoning
        ));
        assert!(matches!(
            ReasoningMechanism::detect("gpt-4o"),
            ReasoningMechanism::Custom
        ));
        assert!(matches!(
            ReasoningMechanism::detect("llama-3.1-70b"),
            ReasoningMechanism::Custom
        ));
        assert!(matches!(
            ReasoningMechanism::detect("qwen3-235b-a22b"),
            ReasoningMechanism::Custom
        ));
    }

    #[test]
    fn test_openai_reasoning_effort_config() {
        let config =
            ReasoningConfig::default_for_mechanism(&ReasoningMechanism::OpenAIReasoningEffort);
        assert!(matches!(
            config.thinking_format,
            Some(ThinkingFormat::Openai)
        ));
        assert!(config.thinking_level_map.is_some());
    }

    #[test]
    fn test_anthropic_no_extra_config() {
        let config = ReasoningConfig::default_for_mechanism(&ReasoningMechanism::AnthropicThinking);
        assert!(config.thinking_format.is_none());
        assert!(config.thinking_level_map.is_none());
    }

    #[test]
    fn test_native_reasoning_no_config() {
        let config = ReasoningConfig::default_for_mechanism(&ReasoningMechanism::NativeReasoning);
        assert!(config.thinking_format.is_none());
        assert!(config.thinking_level_map.is_none());
    }

    #[test]
    fn test_custom_no_defaults() {
        let config = ReasoningConfig::default_for_mechanism(&ReasoningMechanism::Custom);
        assert!(config.thinking_format.is_none());
        assert!(config.thinking_level_map.is_none());
    }

    #[test]
    fn test_qwen_config_serialization() {
        // Example: qwen3-* with enable_thinking
        let config = ReasoningConfig {
            mechanism: ReasoningMechanism::Custom,
            thinking_format: Some(ThinkingFormat::Qwen),
            thinking_level_map: Some(ThinkingLevelMap {
                off: Some(serde_json::json!(false)),
                minimal: Some(serde_json::json!(true)),
                low: Some(serde_json::json!(true)),
                medium: Some(serde_json::json!(true)),
                high: Some(serde_json::json!(true)),
                xhigh: Some(serde_json::json!(true)),
            }),
            compat: None,
        };

        let json = serde_json::to_string_pretty(&config).unwrap();
        println!("Qwen config:\n{}", json);
        assert!(json.contains("\"thinking_format\": \"qwen\""));
        assert!(json.contains("\"off\": false"));
        assert!(json.contains("\"minimal\": true"));
    }

    #[test]
    fn test_qwen_chat_template_config_serialization() {
        // Example: qwen with chat_template_kwargs.enable_thinking
        let config = ReasoningConfig {
            mechanism: ReasoningMechanism::Custom,
            thinking_format: Some(ThinkingFormat::QwenChatTemplate),
            thinking_level_map: Some(ThinkingLevelMap {
                off: Some(serde_json::json!(false)),
                minimal: Some(serde_json::json!(true)),
                low: Some(serde_json::json!(true)),
                medium: Some(serde_json::json!(true)),
                high: Some(serde_json::json!(true)),
                xhigh: Some(serde_json::json!(true)),
            }),
            compat: None,
        };

        let json = serde_json::to_string_pretty(&config).unwrap();
        assert!(json.contains("\"thinking_format\": \"qwen-chat-template\""));
    }

    fn levels(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn splash_qwen4_levels_map_around_the_missing_medium() {
        // The levels llama-swap declares for splash-qwen4-35b: no "medium".
        let config = ReasoningConfig::from_reasoning_effort_levels(&levels(&[
            "none", "low", "high", "xhigh",
        ]))
        .expect("usable levels");
        let map = config.thinking_level_map.as_ref().expect("level map");
        assert_eq!(map.off, Some(serde_json::json!("none")));
        // minimal is equidistant from none and low; ties resolve upward.
        assert_eq!(map.minimal, Some(serde_json::json!("low")));
        assert_eq!(map.low, Some(serde_json::json!("low")));
        // medium is equidistant from low and high; it must not silently drop.
        assert_eq!(map.medium, Some(serde_json::json!("high")));
        assert_eq!(map.high, Some(serde_json::json!("high")));
        assert_eq!(map.xhigh, Some(serde_json::json!("xhigh")));
        assert_eq!(config.thinking_format, Some(ThinkingFormat::Openai));
        assert_eq!(
            config
                .compat
                .as_ref()
                .expect("compat")
                .supports_reasoning_effort,
            Some(true)
        );
    }

    #[test]
    fn full_effort_list_maps_exactly() {
        // The levels llama-swap declares for splash-muse-glimmer: every pi level
        // except minimal has a declared counterpart; minimal rounds up to low.
        let config = ReasoningConfig::from_reasoning_effort_levels(&levels(&[
            "none", "low", "medium", "high", "xhigh",
        ]))
        .expect("usable levels");
        let map = config.thinking_level_map.as_ref().expect("level map");
        assert_eq!(map.off, Some(serde_json::json!("none")));
        assert_eq!(map.minimal, Some(serde_json::json!("low")));
        assert_eq!(map.low, Some(serde_json::json!("low")));
        assert_eq!(map.medium, Some(serde_json::json!("medium")));
        assert_eq!(map.high, Some(serde_json::json!("high")));
        assert_eq!(map.xhigh, Some(serde_json::json!("xhigh")));
    }

    #[test]
    fn two_active_levels_collapse_like_the_ds4_entry() {
        // Same shape as the ds4-server registry entry: only "high" and "max" above
        // zero, so everything between minimal and high collapses to "high".
        let config =
            ReasoningConfig::from_reasoning_effort_levels(&levels(&["none", "high", "max"]))
                .expect("usable levels");
        let map = config.thinking_level_map.as_ref().expect("level map");
        assert_eq!(map.off, Some(serde_json::json!("none")));
        assert_eq!(map.minimal, Some(serde_json::json!("high")));
        assert_eq!(map.medium, Some(serde_json::json!("high")));
        assert_eq!(map.high, Some(serde_json::json!("high")));
        assert_eq!(map.xhigh, Some(serde_json::json!("max")));
    }

    #[test]
    fn no_disable_level_maps_off_to_the_lowest_level() {
        // GLM-style template with no "none" level: off takes the lowest declared
        // level instead (the GLM registry entry's shape).
        let config =
            ReasoningConfig::from_reasoning_effort_levels(&levels(&["low", "high", "max"]))
                .expect("usable levels");
        let map = config.thinking_level_map.as_ref().expect("level map");
        assert_eq!(map.off, Some(serde_json::json!("low")));
        assert_eq!(map.minimal, Some(serde_json::json!("low")));
        assert_eq!(map.medium, Some(serde_json::json!("high")));
        assert_eq!(map.xhigh, Some(serde_json::json!("max")));
    }

    #[test]
    fn unusable_level_lists_are_none() {
        assert!(ReasoningConfig::from_reasoning_effort_levels(&[]).is_none());
        // Unrecognisable levels cannot be ordered against pi's levels.
        assert!(ReasoningConfig::from_reasoning_effort_levels(&levels(&["balanced"])).is_none());
        // A disable-only listing leaves no active level to map onto.
        assert!(ReasoningConfig::from_reasoning_effort_levels(&levels(&["none"])).is_none());
    }
}

// =============================================================================
// Reasoning Registry — per-model overrides
// =============================================================================

/// A single registry entry: a model pattern and its reasoning config.
pub struct RegisteredEntry {
    /// The model pattern (exact ID or glob like `qwen3-*`).
    pub pattern: String,
    /// The reasoning config to apply.
    pub config: ReasoningConfig,
}

/// Global registry of per-model reasoning configurations.
///
/// Lookups are resolved by finding the most specific matching pattern:
/// 1. Exact match (e.g., `"deepseek-r1"`) takes priority
/// 2. Glob patterns (e.g., `"qwen3-*"`) match via simple wildcard
/// 3. If no pattern matches, falls through to `ReasoningMechanism::detect(model)`
///
/// This is initialized with built-in defaults but can be extended at runtime.
pub struct ReasoningRegistry {
    entries: Mutex<Vec<RegisteredEntry>>,
}

impl ReasoningRegistry {
    /// Register a reasoning config for a specific model ID or glob pattern.
    ///
    /// Patterns are matched in registration order. More specific patterns
    /// (exact matches) automatically take priority over broader ones during lookup.
    ///
    /// # Glob syntax
    /// - `*` matches any sequence of characters (including empty)
    /// - Example: `"qwen3-*"` matches `"qwen3-235b-a22b"`, `"qwen3-30b-a3b"`, etc.
    pub fn register(pattern: &str, config: ReasoningConfig) {
        let mut entries = REASONING_REGISTRY.entries.lock().unwrap();
        // Insert at the front so most-recent registrations take priority
        // (exact matches will still sort above globs during lookup)
        entries.insert(
            0,
            RegisteredEntry {
                pattern: pattern.to_string(),
                config,
            },
        );
    }

    /// Look up the reasoning config for a model.
    ///
    /// Returns `Some(config)` if an exact or glob pattern match is found,
    /// otherwise returns `None` (caller should fall back to
    /// `ReasoningConfig::default_for_mechanism(&ReasoningMechanism::detect(model))`).
    pub fn lookup(model: &str) -> Option<ReasoningConfig> {
        let entries = REASONING_REGISTRY.entries.lock().unwrap();
        let lower = model.to_lowercase();

        // First pass: exact match (highest priority)
        for entry in entries.iter() {
            if entry.pattern == model || entry.pattern.to_lowercase() == lower {
                return Some(entry.config.clone());
            }
        }

        // Second pass: glob patterns — prefer more specific matches
        // (longer pattern = more specific)
        let mut best_match: Option<(&RegisteredEntry, usize)> = None;
        for entry in entries.iter() {
            if entry.pattern.contains('*') && Self::pattern_matches(&entry.pattern, &lower) {
                let specificity = entry.pattern.len();
                match &best_match {
                    Some((_, best_spec)) if specificity > *best_spec => {
                        best_match = Some((entry, specificity));
                    }
                    None => {
                        best_match = Some((entry, specificity));
                    }
                    _ => {}
                }
            }
        }

        best_match.map(|(entry, _)| entry.config.clone())
    }

    /// Check if a model name matches a glob pattern.
    /// Supports `*` as a wildcard for any character sequence.
    fn pattern_matches(pattern: &str, model: &str) -> bool {
        let parts: Vec<&str> = pattern.split('*').collect();
        if parts.len() == 1 {
            // No wildcard — exact match (already handled above)
            return pattern.to_lowercase() == model.to_lowercase();
        }

        let mut pos = 0;
        for (i, part) in parts.iter().enumerate() {
            if part.is_empty() {
                continue;
            }
            if i == 0 {
                // Prefix match
                if !model[pos..].starts_with(*part) {
                    return false;
                }
                pos += part.len();
            } else if i == parts.len() - 1 {
                // Suffix match
                if !model.ends_with(*part) {
                    return false;
                }
                break;
            } else {
                // Middle segment — find anywhere after current position
                match model[pos..].find(*part) {
                    Some(idx) => pos += idx + part.len(),
                    None => return false,
                }
            }
        }
        true
    }

    /// Get the reasoning config for a model, falling back to mechanism detection.
    ///
    /// This is the main entry point used by PiAgent:
    /// 1. Check registry for exact/glob match
    /// 2. Fall back to `ReasoningMechanism::detect(model)`
    pub fn get_for_model(model: &str) -> ReasoningConfig {
        if let Some(config) = Self::lookup(model) {
            return config;
        }
        let mechanism = ReasoningMechanism::detect(model);
        ReasoningConfig::default_for_mechanism(&mechanism)
    }

    /// Clear all registered entries. Useful for testing.
    #[cfg(test)]
    pub fn clear() {
        REASONING_REGISTRY.entries.lock().unwrap().clear();
    }

    /// Register built-in defaults. Call this once at application startup.
    pub fn register_defaults() {
        // Anthropic models — native thinking, no extra config needed
        Self::register(
            "claude-*",
            ReasoningConfig {
                mechanism: ReasoningMechanism::AnthropicThinking,
                thinking_format: None,
                thinking_level_map: None,
                compat: None,
            },
        );
        Self::register(
            "sonnet",
            ReasoningConfig {
                mechanism: ReasoningMechanism::AnthropicThinking,
                thinking_format: None,
                thinking_level_map: None,
                compat: None,
            },
        );
        Self::register(
            "opus",
            ReasoningConfig {
                mechanism: ReasoningMechanism::AnthropicThinking,
                thinking_format: None,
                thinking_level_map: None,
                compat: None,
            },
        );
        Self::register(
            "haiku",
            ReasoningConfig {
                mechanism: ReasoningMechanism::AnthropicThinking,
                thinking_format: None,
                thinking_level_map: None,
                compat: None,
            },
        );

        // OpenAI o-series — reasoning_effort (thinkingFormat=openai is default)
        Self::register(
            "o3-*",
            ReasoningConfig {
                mechanism: ReasoningMechanism::OpenAIReasoningEffort,
                thinking_format: Some(ThinkingFormat::Openai),
                thinking_level_map: Some(ThinkingLevelMap {
                    off: Some(serde_json::json!("disabled")),
                    minimal: Some(serde_json::json!("low")),
                    low: Some(serde_json::json!("low")),
                    medium: Some(serde_json::json!("medium")),
                    high: Some(serde_json::json!("high")),
                    xhigh: Some(serde_json::json!("high")),
                }),
                compat: None,
            },
        );
        Self::register(
            "o1-*",
            ReasoningConfig {
                mechanism: ReasoningMechanism::OpenAIReasoningEffort,
                thinking_format: Some(ThinkingFormat::Openai),
                thinking_level_map: Some(ThinkingLevelMap {
                    off: Some(serde_json::json!("disabled")),
                    minimal: Some(serde_json::json!("low")),
                    low: Some(serde_json::json!("low")),
                    medium: Some(serde_json::json!("medium")),
                    high: Some(serde_json::json!("high")),
                    xhigh: Some(serde_json::json!("high")),
                }),
                compat: None,
            },
        );

        // Qwen3 — enable_thinking kwarg (thinkingFormat=qwen)
        Self::register(
            "qwen3-*",
            ReasoningConfig {
                mechanism: ReasoningMechanism::Custom,
                thinking_format: Some(ThinkingFormat::Qwen),
                thinking_level_map: Some(ThinkingLevelMap {
                    off: Some(serde_json::json!(false)),
                    minimal: Some(serde_json::json!(true)),
                    low: Some(serde_json::json!(true)),
                    medium: Some(serde_json::json!(true)),
                    high: Some(serde_json::json!(true)),
                    xhigh: Some(serde_json::json!(true)),
                }),
                compat: None,
            },
        );

        // DS4 (custom ds4-server) — reasoning_effort param. ds4-server only exposes
        // HIGH and MAX above zero: "minimal".."high" collapse to "high", "xhigh"
        // maps to true MAX, and reasoning is disabled with "none" (NOT "off" —
        // any unrecognized value is a hard parse error).
        Self::register(
            "ds4-*",
            ReasoningConfig {
                mechanism: ReasoningMechanism::Custom,
                thinking_format: Some(ThinkingFormat::Openai),
                thinking_level_map: Some(ThinkingLevelMap {
                    off: Some(serde_json::json!("none")),
                    minimal: Some(serde_json::json!("high")),
                    low: Some(serde_json::json!("high")),
                    medium: Some(serde_json::json!("high")),
                    high: Some(serde_json::json!("high")),
                    xhigh: Some(serde_json::json!("max")),
                }),
                compat: Some(CompatConfig {
                    supports_developer_role: None,
                    supports_reasoning_effort: Some(true),
                }),
            },
        );

        // DeepSeek-V4-Flash-0731 (llama-swap) — same reasoning_effort semantics as
        // the ds4-server above: only "high"/"max" above zero, "none" disables.
        Self::register(
            "deepseek-v4-flash-0731",
            ReasoningConfig {
                mechanism: ReasoningMechanism::Custom,
                thinking_format: Some(ThinkingFormat::Openai),
                thinking_level_map: Some(ThinkingLevelMap {
                    off: Some(serde_json::json!("none")),
                    minimal: Some(serde_json::json!("high")),
                    low: Some(serde_json::json!("high")),
                    medium: Some(serde_json::json!("high")),
                    high: Some(serde_json::json!("high")),
                    xhigh: Some(serde_json::json!("max")),
                }),
                compat: Some(CompatConfig {
                    supports_developer_role: None,
                    supports_reasoning_effort: Some(true),
                }),
            },
        );

        // GLM-5.x (e.g. GLM-5.3-Flash, exposed by llama-swap as "glm53-flash") —
        // OpenAI-style `reasoning_effort` param. The GLM chat template only
        // recognizes "low" and "high"; ANY other value ("medium", "max", or a
        // missing param) resolves to the default "max" (highest effort). So every
        // pi level must be mapped explicitly, otherwise a "medium" selection is
        // sent verbatim and GLM silently runs at max:
        //   off/minimal/low -> "low", medium -> "high", high/xhigh/max -> "max".
        // pi's "medium" is GLM's "high" — without this map a medium selection
        // would silently run at max. GLM-5.3-Flash forces thinking (no true "off").
        Self::register(
            "glm*",
            ReasoningConfig {
                mechanism: ReasoningMechanism::Custom,
                thinking_format: Some(ThinkingFormat::Openai),
                thinking_level_map: Some(ThinkingLevelMap {
                    off: Some(serde_json::json!("low")),
                    minimal: Some(serde_json::json!("low")),
                    low: Some(serde_json::json!("low")),
                    medium: Some(serde_json::json!("high")),
                    high: Some(serde_json::json!("max")),
                    xhigh: Some(serde_json::json!("max")),
                }),
                compat: Some(CompatConfig {
                    supports_developer_role: None,
                    supports_reasoning_effort: Some(true),
                }),
            },
        );
    }
}

static REASONING_REGISTRY: LazyLock<ReasoningRegistry> = LazyLock::new(|| ReasoningRegistry {
    entries: Mutex::new(Vec::new()),
});

#[cfg(test)]
mod registry_tests {
    use super::*;
    use std::sync::LazyLock;
    use std::sync::Mutex;

    /// Serializes tests that mutate the global REASONING_REGISTRY. The
    /// registry is a process-wide static; without this, parallel tests racing
    /// on clear()/register()/lookup() fail nondeterministically.
    static TEST_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    #[test]
    fn test_exact_match_priority() {
        let _guard = TEST_LOCK.lock().unwrap();
        // Register a broad pattern then a specific override
        ReasoningRegistry::register(
            "qwen-*",
            ReasoningConfig {
                mechanism: ReasoningMechanism::Custom,
                thinking_format: None,
                thinking_level_map: None,
                compat: None,
            },
        );
        ReasoningRegistry::register(
            "qwen3-235b-a22b",
            ReasoningConfig {
                mechanism: ReasoningMechanism::AnthropicThinking,
                thinking_format: None,
                thinking_level_map: None,
                compat: None,
            },
        );

        let specific = ReasoningRegistry::lookup("qwen3-235b-a22b").unwrap();
        assert!(matches!(
            specific.mechanism,
            ReasoningMechanism::AnthropicThinking
        ));
    }

    #[test]
    fn test_glob_pattern_match() {
        let _guard = TEST_LOCK.lock().unwrap();
        ReasoningRegistry::register(
            "llama-*",
            ReasoningConfig {
                mechanism: ReasoningMechanism::Custom,
                thinking_format: None,
                thinking_level_map: None,
                compat: None,
            },
        );

        let config = ReasoningRegistry::lookup("llama-3.1-70b").unwrap();
        assert!(matches!(config.mechanism, ReasoningMechanism::Custom));
    }

    #[test]
    fn test_no_match_returns_none() {
        let _guard = TEST_LOCK.lock().unwrap();
        let result = ReasoningRegistry::lookup("unknown-model-xyz");
        assert!(result.is_none());
    }

    #[test]
    fn test_get_for_model_fallback() {
        let _guard = TEST_LOCK.lock().unwrap();
        // No registrations — should fall back to detect
        let config = ReasoningRegistry::get_for_model("o3-mini");
        assert!(matches!(
            config.mechanism,
            ReasoningMechanism::OpenAIReasoningEffort
        ));
    }

    #[test]
    fn test_qwen3_builtin_registration() {
        let _guard = TEST_LOCK.lock().unwrap();
        // Reset registry to avoid pollution from other tests
        ReasoningRegistry::clear();
        ReasoningRegistry::register_defaults();
        let config = ReasoningRegistry::get_for_model("qwen3-235b-a22b");
        assert_eq!(config.thinking_format, Some(ThinkingFormat::Qwen));
        let map = config
            .thinking_level_map
            .as_ref()
            .expect("qwen3 should have level map");
        assert_eq!(map.off, Some(serde_json::json!(false)));
        assert_eq!(map.high, Some(serde_json::json!(true)));
    }

    #[test]
    fn test_ds4_builtin_registration() {
        let _guard = TEST_LOCK.lock().unwrap();
        // Reset registry to avoid pollution from other tests
        ReasoningRegistry::clear();
        ReasoningRegistry::register_defaults();

        let config = ReasoningRegistry::get_for_model("ds4-flash");
        assert_eq!(config.thinking_format, Some(ThinkingFormat::Openai));

        // ds4-server only exposes HIGH and MAX above zero: every level between
        // minimal and high collapses to "high", and xhigh maps to true "max".
        let map = config
            .thinking_level_map
            .as_ref()
            .expect("ds4 should have level map");
        assert_eq!(map.off, Some(serde_json::json!("none")));
        assert_eq!(map.minimal, Some(serde_json::json!("high")));
        assert_eq!(map.low, Some(serde_json::json!("high")));
        assert_eq!(map.medium, Some(serde_json::json!("high")));
        assert_eq!(map.high, Some(serde_json::json!("high")));
        assert_eq!(map.xhigh, Some(serde_json::json!("max")));

        // pi must emit `reasoning_effort` for ds4; flag it as supported.
        let compat = config.compat.as_ref().expect("ds4 should have compat");
        assert_eq!(compat.supports_reasoning_effort, Some(true));
    }

    #[test]
    fn test_deepseek_v4_flash_0731_registration() {
        let _guard = TEST_LOCK.lock().unwrap();
        // Reset registry to avoid pollution from other tests
        ReasoningRegistry::clear();
        ReasoningRegistry::register_defaults();

        let config = ReasoningRegistry::get_for_model("deepseek-v4-flash-0731");
        assert_eq!(config.thinking_format, Some(ThinkingFormat::Openai));

        // DeepSeek-V4 only exposes HIGH and MAX above zero; "none" disables.
        let map = config
            .thinking_level_map
            .as_ref()
            .expect("ds4-0731 should have level map");
        assert_eq!(map.off, Some(serde_json::json!("none")));
        assert_eq!(map.minimal, Some(serde_json::json!("high")));
        assert_eq!(map.low, Some(serde_json::json!("high")));
        assert_eq!(map.medium, Some(serde_json::json!("high")));
        assert_eq!(map.high, Some(serde_json::json!("high")));
        assert_eq!(map.xhigh, Some(serde_json::json!("max")));

        let compat = config.compat.as_ref().expect("ds4-0731 should have compat");
        assert_eq!(compat.supports_reasoning_effort, Some(true));
    }

    #[test]
    fn test_glm_builtin_registration() {
        let _guard = TEST_LOCK.lock().unwrap();
        // Reset registry to avoid pollution from other tests
        ReasoningRegistry::clear();
        ReasoningRegistry::register_defaults();

        let config = ReasoningRegistry::get_for_model("glm53-flash");
        assert_eq!(config.thinking_format, Some(ThinkingFormat::Openai));

        // GLM only accepts low/high/max and defaults to MAX on any unrecognized
        // value, so pi's "medium" must map to GLM's "high" (never "max").
        let map = config
            .thinking_level_map
            .as_ref()
            .expect("glm should have level map");
        assert_eq!(map.off, Some(serde_json::json!("low")));
        assert_eq!(map.minimal, Some(serde_json::json!("low")));
        assert_eq!(map.low, Some(serde_json::json!("low")));
        assert_eq!(map.medium, Some(serde_json::json!("high")));
        assert_eq!(map.high, Some(serde_json::json!("max")));
        assert_eq!(map.xhigh, Some(serde_json::json!("max")));

        // pi must emit `reasoning_effort` for glm; flag it as supported.
        let compat = config.compat.as_ref().expect("glm should have compat");
        assert_eq!(compat.supports_reasoning_effort, Some(true));
    }
}
