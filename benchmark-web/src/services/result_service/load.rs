//! Result loading: scanning the results directory and keeping the in-memory cache fresh.

use super::trace::{parse_chars_from_trace, parse_tokens_from_trace, parse_trace_counts};
use super::{CachedResult, LoadingStatus, ResultService};

use anyhow::Result;
use benchmark_types::util::recover_poisoned;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use tracing::{info, warn};

impl ResultService {
    /// Load all result files into the in-memory cache using parallel processing.
    pub fn load_all_results(&self) {
        info!(
            "Loading all results into cache from: {}",
            self.results_dir.display()
        );

        if !self.results_dir.exists() {
            warn!(
                "Results directory does not exist: {}",
                self.results_dir.display()
            );
            return;
        }

        // Collect all result file paths first (this is fast, just directory traversal).
        // Recursive so category-namespaced results (e.g. `{agent}-{model}/aoc2015/`)
        // are discovered too.
        let mut result_paths: Vec<PathBuf> = Vec::new();
        let mut stack: Vec<PathBuf> = vec![self.results_dir.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let filename = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                if filename.starts_with("result_") && filename.ends_with(".json") {
                    result_paths.push(path);
                }
            }
        }

        let total_files = result_paths.len();
        info!("Found {} result files to process", total_files);

        // Startup migration: externalise the large `output` attachment from result
        // JSON into sidecar files before anything is cached, so the in-memory cache
        // only ever holds core result data.
        let migrated = Self::migrate_inline_outputs(&result_paths);
        if migrated > 0 {
            info!(
                "Migrated output of {} result files to sidecar files",
                migrated
            );
        }

        // Shared collections for errors and skipped files
        let error_count = AtomicUsize::new(0);
        let error_messages: Arc<RwLock<Vec<String>>> = Arc::new(RwLock::new(Vec::new()));
        let skipped_count = AtomicUsize::new(0);
        let skipped_files: Arc<RwLock<Vec<String>>> = Arc::new(RwLock::new(Vec::new()));

        // Process files in parallel using rayon
        // Cache key: legacy `{directory}/{language}/{exercise}` for non-MMLU
        // categories; category-qualified `{directory}/{language}/{exercise}/mmlu`
        // for MMLU (see `cache_key_for`). `directory` = {agent}-{model} (internal
        // implementation detail); URLs use separate agent/model.
        let results: Vec<(String, CachedResult)> = result_paths
            .par_iter()
            .filter_map(|file_path| {
                match Self::load_cached_result(file_path) {
                    Ok(Some(cached_result)) => {
                        // Internal cache key uses directory name; URLs use separate agent/model
                        let cache_key = super::cache_key_for(
                            &cached_result.directory,
                            &cached_result.language,
                            &cached_result.exercise,
                            &cached_result.category,
                        );
                        Some((cache_key, cached_result))
                    }
                    Ok(None) => {
                        // Not a valid exercise result - log why it was skipped
                        skipped_count.fetch_add(1, Ordering::SeqCst);
                        let file_name = file_path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| "unknown".to_string());
                        let parent = file_path
                            .parent()
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_else(|| "unknown".to_string());

                        if let Ok(mut skipped) = skipped_files.write() {
                            skipped.push(format!("{}/{}", parent, file_name));
                        }
                        None
                    }
                    Err(e) => {
                        // Increment error counter and store message
                        error_count.fetch_add(1, Ordering::SeqCst);
                        let error_msg = format!("Failed to load {}: {}", file_path.display(), e);
                        if let Ok(mut errors) = error_messages.write() {
                            errors.push(error_msg);
                        }
                        None
                    }
                }
            })
            .collect();

        let count = results.len();
        let actual_error_count = error_count.load(Ordering::SeqCst);
        let actual_skipped_count = skipped_count.load(Ordering::SeqCst);

        // Summary of what happened
        info!(
            "Parallel load complete: {} files processed, {} loaded successfully, {} skipped (invalid format), {} errors",
            total_files, count, actual_skipped_count, actual_error_count
        );

        // Log skipped files (not valid exercise results)
        if actual_skipped_count > 0 {
            info!(
                "Skipped {} files that are not valid exercise results:",
                actual_skipped_count
            );
            if let Ok(skipped) = skipped_files.read() {
                for file_path in skipped.iter().take(10) {
                    // Extract just the relative path from results dir for readability
                    let relative = file_path
                        .strip_prefix(self.results_dir.to_string_lossy().as_ref())
                        .unwrap_or(file_path);
                    info!("  - {}", relative);
                }
                if skipped.len() > 10 {
                    info!("  ... and {} more files", skipped.len() - 10);
                }
            }
        }

        // Log actual errors if any occurred
        if actual_error_count > 0 {
            info!(
                "Encountered {} actual errors while loading result files:",
                actual_error_count
            );
            if let Ok(errors) = error_messages.read() {
                for error_msg in errors.iter().take(10) {
                    info!("  - {}", error_msg);
                }
                if errors.len() > 10 {
                    info!("  ... and {} more errors", errors.len() - 10);
                }
            }
        }

        // Now merge results into the shared cache (single-threaded, fast write)
        let mut cached = recover_poisoned(self.cached_results.write());
        let mut models: Vec<String> = Vec::new();

        for (cache_key, cached_result) in results {
            // Duplicate MMLU records that collapse onto one cache key resolve
            // newest-result-wins (full-precision end timestamp, then persisted
            // attempts, then source path) - never by rayon/traversal order.
            // Non-MMLU keys keep the legacy last-write-wins behaviour.
            let is_mmlu = benchmark_types::Category::parse(&cached_result.category)
                == benchmark_types::Category::Mmlu;
            let replace = match cached.get(&cache_key) {
                Some(existing) if is_mmlu => super::mmlu_is_newer(&cached_result, existing),
                _ => true,
            };
            if replace {
                cached.insert(cache_key, cached_result.clone());
            }
            models.push(cached_result.model);
        }

        models.sort();
        models.dedup();

        drop(cached);

        // Update models cache
        let mut models_cache = recover_poisoned(self.cached_models.write());
        *models_cache = models;

        // Update result count
        self.result_count.store(count, Ordering::SeqCst);

        info!(
            "Loaded {} cached result files into cache ({} errors)",
            count, actual_error_count
        );
        info!("Cached models: {:?}", models_cache);
    }

    /// Startup migration: move the `output` attachment out of result JSON files.
    ///
    /// The result JSON is core run data (success, duration, tokens, timestamps);
    /// the agent's final `output` is an attachment and gets the same treatment the
    /// traces got when they moved out of the result JSON: it is externalised into a
    /// sidecar `output_{prefix}.txt` next to the result file and the JSON field is
    /// blanked. The in-memory cache then never holds the blob — averaging ~63 KB
    /// across the ~20k result files it alone cost the pod its 4Gi limit.
    ///
    /// Idempotent: files whose `output` is empty or absent are skipped, so each
    /// restart only migrates results written since the last one. The sidecar is
    /// rewritten on every migration so it always mirrors the current result JSON;
    /// a result the runner overwrote (faster success) carries fresh output inline
    /// again and [`read_verdict`](super::read_verdict) prefers it over the stale
    /// sidecar until the next migration.
    ///
    /// Returns the number of files migrated.
    fn migrate_inline_outputs(result_paths: &[PathBuf]) -> usize {
        use rayon::prelude::*;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let migrated = AtomicUsize::new(0);
        result_paths.par_iter().for_each(|path| {
            let Ok(content) = fs::read_to_string(path) else {
                return;
            };
            // Parse as a generic value so the rewrite preserves every other field.
            let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&content) else {
                return; // The loader logs deserialisation errors; not this pass's job.
            };
            let output = value.get("output").and_then(|v| v.as_str()).unwrap_or("");
            if output.is_empty() {
                return; // Already migrated, or never carried an output.
            }

            let Some(parent) = path.parent() else {
                return;
            };
            let filename = path.file_name().unwrap_or_default().to_string_lossy();
            let prefix = Self::derive_trace_prefix(&filename);
            let sidecar = parent.join(format!("output_{prefix}.txt"));

            // Write the sidecar first: if the process dies between the two writes,
            // the next run re-migrates the file (inline output still present).
            if fs::write(&sidecar, output).is_err() {
                warn!("Failed to write output sidecar {}", sidecar.display());
                return;
            }
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    "output".to_string(),
                    serde_json::Value::String(String::new()),
                );
            }
            match serde_json::to_string_pretty(&value) {
                Ok(pretty) => {
                    let tmp = path.with_extension("json.tmp");
                    match fs::write(&tmp, pretty).and_then(|()| fs::rename(&tmp, path)) {
                        Ok(()) => {
                            migrated.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(e) => warn!("Failed to rewrite {}: {}", path.display(), e),
                    }
                }
                Err(e) => warn!("Failed to serialise {}: {}", path.display(), e),
            }
        });
        migrated.load(Ordering::SeqCst)
    }

    /// Load a single result file into a CachedResult.
    pub(super) fn load_cached_result(file_path: &Path) -> Result<Option<CachedResult>> {
        let content = fs::read_to_string(file_path)?;

        // A missing field is distinguishable from a genuine zero only in the raw JSON.
        // New results carry both fields; old results are backfilled once and then read
        // directly, so a restart does not re-parse every trace.
        let has_model_timing =
            content.contains("\"model_time_ms\"") || content.contains("\"modelTimeMs\"");
        let has_tool_timing =
            content.contains("\"tool_time_ms\"") || content.contains("\"toolTimeMs\"");
        let needs_timing_backfill = !(has_model_timing && has_tool_timing);

        // Deserialize as AgentResult (handles both camelCase and snake_case via serde aliases)
        let agent_result: benchmark_types::agent::AgentResult = match serde_json::from_str(&content)
        {
            Ok(r) => r,
            Err(e) => {
                // Log first few deserialization errors for debugging
                static ERROR_COUNT: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                let count = ERROR_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if count < 3 {
                    warn!(
                        "Failed to deserialize {}: {}\nContent preview: {}",
                        file_path.display(),
                        e,
                        content.chars().take(200).collect::<String>()
                    );
                }
                return Ok(None);
            }
        };

        // Skip if it doesn't have the required fields (empty exercise name means it's not a real result)
        if agent_result.exercise_name.is_empty() || agent_result.language.is_empty() {
            static SKIP_COUNT: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            let count = SKIP_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if count < 3 {
                info!(
                    "Skipped {} - empty exercise_name='{}' or language='{}'",
                    file_path.display(),
                    agent_result.exercise_name,
                    agent_result.language
                );
            }
            return Ok(None);
        }

        let filename = file_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        // `directory` is the `{agent}-{model}` run directory. Results may be
        // nested under a category subdirectory (e.g. `{agent}-{model}/aoc2015/`),
        // so walk up past any category-namespaced component to the run dir.
        let directory = Self::derive_run_directory(file_path);

        // Use fields from the deserialized AgentResult
        let exercise = agent_result.exercise_name.clone();
        let language = agent_result.language.clone();
        let success = agent_result.success;

        // Model: use from result if present, otherwise derive from directory
        let model = if !agent_result.model.is_empty() {
            agent_result.model.clone()
        } else {
            directory.clone()
        };

        // Timestamp: format end_time as RFC3339
        let timestamp = if !agent_result.end_time.is_empty() {
            Some(agent_result.end_time.clone())
        } else {
            None
        };

        let start_time = agent_result.start_time.clone();
        let end_time = agent_result.end_time.clone();

        // Agent: derive from filename: result_<agent>_<lang>_<exercise>.json
        let agent = if let Some(without_prefix) = filename.strip_prefix("result_") {
            without_prefix
                .split('_')
                .next()
                .unwrap_or("unknown")
                .to_string()
        } else {
            "unknown".to_string()
        };

        // Duration: convert ms to seconds for storage (will be formatted later)
        let duration_seconds = if agent_result.duration_ms > 0 {
            agent_result.duration_ms as f64 / 1000.0
        } else {
            0.0
        };

        let error_message = agent_result.error_message.clone();
        let grading_duration_ms = agent_result.grading_duration_ms;

        // Build results list for backward compatibility
        // Store duration as numeric value for proper sorting, format later for display.
        // `output` is deliberately NOT cached: it is an attachment migrated to a
        // sidecar file (see `migrate_inline_outputs`); the detail page reads it via
        // `read_verdict` instead of holding ~63 KB per result resident.
        let mut single_result = HashMap::new();
        single_result.insert("language".to_string(), language.clone());
        single_result.insert("exercise".to_string(), exercise.clone());
        single_result.insert("success".to_string(), success.to_string());
        single_result.insert("duration".to_string(), duration_seconds.to_string());

        let total_exercises = 1;
        let successful = if success { 1 } else { 0 };
        let failed = if success { 0 } else { 1 };
        let success_rate = if successful > 0 {
            "100.0%".to_string()
        } else {
            "0.0%".to_string()
        };

        // Check for existing trace files on disk (embedded traces are legacy and ignored).
        // For category-namespaced results ({agent}-{model}/{category}/) the trace is
        // written into the run dir ({agent}-{model}/), so search both the result's
        // directory and its parent.
        let trace_prefix = Self::derive_trace_prefix(&filename);
        let mut trace_dirs: Vec<&Path> = Vec::new();
        if let Some(parent) = file_path.parent() {
            trace_dirs.push(parent);
            if let Some(grandparent) = parent.parent() {
                trace_dirs.push(grandparent);
            }
        }
        let trace_path = trace_dirs.into_iter().find_map(|dir| {
            let jsonl_path = dir.join(format!("trace_{}.jsonl", trace_prefix));
            if jsonl_path.exists() {
                Some(jsonl_path.to_string_lossy().to_string())
            } else {
                let html_path = dir.join(format!("trace_{}.html", trace_prefix));
                if html_path.exists() {
                    Some(html_path.to_string_lossy().to_string())
                } else {
                    None
                }
            }
        });

        // Backfill model/tool time for old result files that predate these fields. New
        // results carry them; a trace is the source of truth when they are absent.
        let (model_time_ms, tool_time_ms) = if !needs_timing_backfill {
            (agent_result.model_time_ms, agent_result.tool_time_ms)
        } else if let Some(ref trace_path) = trace_path {
            let timings = benchmark_core::trace_timing::parse_trace_timings(Path::new(trace_path));
            // Persist the backfill once. Writing zeros too is deliberate: it marks the
            // fields as checked so the next load does not parse the same trace again.
            if let Err(e) =
                Self::persist_timings(file_path, timings.model_time_ms, timings.tool_time_ms)
            {
                warn!(
                    "Failed to persist timing backfill in {}: {}",
                    file_path.display(),
                    e
                );
            }
            (timings.model_time_ms, timings.tool_time_ms)
        } else {
            (agent_result.model_time_ms, agent_result.tool_time_ms)
        };

        // Use tokens from deserialized result if present, otherwise parse from trace file
        let (input_tokens, output_tokens, cached_input_tokens, uncached_input_tokens) =
            if agent_result.input_tokens > 0 || agent_result.output_tokens > 0 {
                // Tokens already in the result file
                (
                    agent_result.input_tokens,
                    agent_result.output_tokens,
                    agent_result.cached_input_tokens,
                    agent_result.uncached_input_tokens,
                )
            } else if let Some(ref trace_path_str) = trace_path {
                if trace_path_str.ends_with(".jsonl") {
                    // Parse tokens from trace file
                    let trace_path_buf = PathBuf::from(trace_path_str);
                    parse_tokens_from_trace(&trace_path_buf, &agent)
                } else {
                    (0, 0, 0, 0)
                }
            } else {
                (0, 0, 0, 0)
            };

        // Parse character counts from trace file (tokenizer-independent text volume)
        let (input_chars, output_chars) = if let Some(ref tp) = trace_path {
            let trace_path_buf = PathBuf::from(tp);
            parse_chars_from_trace(&trace_path_buf)
        } else {
            (0, 0)
        };

        // Parse turn count and tool call count from trace file
        let (turn_count, tool_call_count) = if let Some(ref tp) = trace_path {
            let trace_path_buf = PathBuf::from(tp);
            parse_trace_counts(&trace_path_buf, &agent)
        } else {
            (0, 0)
        };

        Ok(Some(CachedResult {
            filename,
            directory,
            exercise,
            path: file_path.to_string_lossy().to_string(),
            timestamp,
            agent,
            language,
            category: agent_result.category.to_string(),
            model,
            total_exercises,
            successful,
            failed,
            success_rate,
            results: vec![single_result],
            trace_path: trace_path.clone(),
            has_trace_file: trace_path.is_some(),
            model_time_ms,
            tool_time_ms,
            input_tokens,
            output_tokens,
            cached_input_tokens,
            uncached_input_tokens,
            input_chars,
            output_chars,
            turn_count,
            tool_call_count,
            start_time,
            end_time,
            error_message,
            grading_duration_ms,
            mmlu_graded: agent_result.mmlu_graded,
            qa_graded: agent_result.qa_graded,
            attempts: agent_result.attempts,
        }))
    }

    /// Derive the `{agent}-{model}` run directory from a result file path.
    ///
    /// Results live at `{results_dir}/{agent}-{model}/result_*.json` or, for a
    /// non-default category, `{results_dir}/{agent}-{model}/{category}/result_*.json`.
    /// Returns the `{agent}-{model}` component (the first path segment under the
    /// results dir), falling back to the immediate parent name.
    /// Patch a result file with timing fields, atomically.
    fn persist_timings(file_path: &Path, model_time_ms: u64, tool_time_ms: u64) -> Result<()> {
        let content = fs::read_to_string(file_path)?;
        let mut value: serde_json::Value = serde_json::from_str(&content)?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("result file is not a JSON object"))?;
        object.insert(
            "model_time_ms".to_string(),
            serde_json::Value::Number(serde_json::Number::from(model_time_ms)),
        );
        object.insert(
            "tool_time_ms".to_string(),
            serde_json::Value::Number(serde_json::Number::from(tool_time_ms)),
        );
        let pretty = serde_json::to_string_pretty(&value)?;
        let tmp = file_path.with_extension("json.tmp");
        fs::write(&tmp, pretty)?;
        fs::rename(&tmp, file_path)?;
        tracing::debug!(
            "Backfilled model_time_ms={} tool_time_ms={} in {}",
            model_time_ms,
            tool_time_ms,
            file_path.display()
        );
        Ok(())
    }

    pub(super) fn derive_run_directory(file_path: &Path) -> String {
        // Walk from the file's parent up to find a component that looks like a
        // run dir (`{agent}-{model}`) — i.e. not a known category name.
        let mut current = file_path.parent();
        while let Some(dir) = current {
            if let Some(name) = dir.file_name().and_then(|n| n.to_str()) {
                // Category subdirs are single, non-dashed names like `aoc2015`;
                // run dirs are `{agent}-{model}` (contain a hyphen). Prefer the
                // first non-category ancestor. The category names come from
                // `Category::ALL`, so every category — including the QA ones
                // (`gpqa`, `mmlupro`, `aime`) — is recognized: a hardcoded list
                // once missed `gpqa`, which cached every GPQA result under the
                // constant directory `gpqa` and collided same-question runs
                // across models onto one cache key.
                let is_category = benchmark_types::Category::ALL
                    .iter()
                    .any(|c| c.to_string() == name);
                if !is_category {
                    return name.to_string();
                }
            }
            current = dir.parent();
        }
        file_path
            .parent()
            .and_then(|p| p.file_name())
            .unwrap_or_default()
            .to_string_lossy()
            .to_string()
    }

    /// Derive trace prefix from result filename.
    pub(super) fn derive_trace_prefix(filename: &str) -> String {
        if let Some(without_prefix) = filename.strip_prefix("result_") {
            // Remove "result_"
            let without_ext = without_prefix.trim_end_matches(".json");
            // Remove agent prefix: <agent>_<lang>_<exercise> -> <lang>_<exercise>
            if let Some(first_underscore) = without_ext.find('_') {
                without_ext[first_underscore + 1..].to_string()
            } else {
                without_ext.to_string()
            }
        } else {
            filename.trim_end_matches(".json").to_string()
        }
    }

    /// Refresh the result cache.
    /// Refresh the in-memory cache, but only if more than 5 seconds have passed
    /// since the last refresh (to avoid rebuilding on every request).
    pub fn refresh_cache(&self) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let mut last = recover_poisoned(self.last_refresh.lock());
        if now - *last > 5000 {
            self.load_all_results();
            *last = now;
        }
    }

    /// Update the in-memory cache with a single new or updated result file.
    /// Reads only that one file from disk and inserts it into the cache under the
    /// category-aware cache key (legacy `{directory}/{language}/{exercise}` for
    /// non-MMLU, `{directory}/{language}/{exercise}/mmlu` for MMLU). A duplicate
    /// MMLU record that collapses onto an existing key resolves newest-result-wins
    /// (matching the bulk load), never by write order; non-MMLU keys keep the
    /// legacy replace-existing behaviour. This is much more efficient than a full
    /// cache reload when exactly one result has been written to disk (e.g., after a
    /// benchmark exercise completes).
    pub fn update_single_result(&self, file_path: &Path) {
        info!("Updating single result from file: {}", file_path.display());

        match Self::load_cached_result(file_path) {
            Ok(Some(cached_result)) => {
                let cache_key = super::cache_key_for(
                    &cached_result.directory,
                    &cached_result.language,
                    &cached_result.exercise,
                    &cached_result.category,
                );
                let is_mmlu = benchmark_types::Category::parse(&cached_result.category)
                    == benchmark_types::Category::Mmlu;
                let mut cached = recover_poisoned(self.cached_results.write());
                // MMLU duplicates under one key resolve newest-result-wins; non-MMLU
                // keys keep the legacy overwrite.
                let replace = match cached.get(&cache_key) {
                    Some(existing) if is_mmlu => super::mmlu_is_newer(&cached_result, existing),
                    _ => true,
                };
                let was_present = cached.contains_key(&cache_key);
                if replace {
                    cached.insert(cache_key.clone(), cached_result.clone());
                }
                drop(cached);

                // Also ensure the model is in the models list
                let mut models = recover_poisoned(self.cached_models.write());
                if !models.contains(&cached_result.model) {
                    models.push(cached_result.model.clone());
                    models.sort();
                    models.dedup();
                }
                drop(models);

                if was_present && replace {
                    info!("Updated existing cached result: {}", cache_key);
                } else if was_present {
                    info!(
                        "Kept newer existing cached result (incoming is older): {}",
                        cache_key
                    );
                } else {
                    info!("Inserted new cached result: {}", cache_key);
                }
            }
            Ok(None) => {
                // Not a valid exercise result file (e.g., a summary file), ignore silently
            }
            Err(e) => {
                warn!(
                    "Failed to update single result from {}: {}",
                    file_path.display(),
                    e
                );
            }
        }
    }

    /// Check if initial cache loading is complete.
    pub fn is_loaded(&self) -> bool {
        self.loaded.load(Ordering::SeqCst)
    }

    /// Get the number of results currently in cache.
    pub fn result_count(&self) -> usize {
        self.result_count.load(Ordering::SeqCst)
    }

    /// Get loading status information.
    pub fn get_loading_status(&self) -> LoadingStatus {
        LoadingStatus {
            loaded: self.loaded.load(Ordering::SeqCst),
            result_count: self.result_count.load(Ordering::SeqCst),
        }
    }

    /// Get the results directory.
    pub fn results_dir(&self) -> &Path {
        &self.results_dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use benchmark_types::agent::AgentResult;
    use benchmark_types::Category;

    /// Write a result file into a `{agent}-{model}` run dir and run the full
    /// startup path (output migration + cache load) over it.
    fn load_with_migration(json: &str, filename: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let run_dir = dir.path().join("pi-test-model");
        fs::create_dir_all(&run_dir).expect("run dir");
        let path = run_dir.join(filename);
        fs::write(&path, json).expect("write result");
        let service = ResultService::empty(dir.path().to_path_buf());
        service.load_all_results();
        (dir, path)
    }

    /// A phased SWE-bench result carries the grading verdict and the grading phase
    /// duration. The verdict is an attachment: the startup migration must move it
    /// out of the result JSON into a sidecar (the cache must not hold it), and
    /// `read_verdict` must surface it. The grading duration and error message stay
    /// projected onto the cache.
    #[test]
    fn a_phased_result_migrates_its_verdict_and_keeps_grading_fields() {
        let (_dir, path) = load_with_migration(
            r##"{
              "exerciseName": "sympy__sympy-13773",
              "language": "python",
              "model": "desktop/splash-qwen4-35b",
              "success": false,
              "exitCode": 0,
              "duration": 155000,
              "startTime": "2026-12-19T17:06:06.155Z",
              "endTime": "2026-12-19T17:08:32.447Z",
              "modelTimeMs": 116091,
              "toolTimeMs": 28852,
              "output": "UNRESOLVED (F2P 0/1, P2P 69/69)",
              "errorMessage": "UNRESOLVED \u2014 F2P failed: test_matmul",
              "grading_duration_ms": 48213
            }"##,
            "result_pi_python_sympy__sympy-13773.json",
        );

        // The sidecar holds the exact output, verbatim.
        let sidecar = path
            .parent()
            .unwrap()
            .join("output_python_sympy__sympy-13773.txt");
        assert_eq!(
            fs::read_to_string(&sidecar).expect("sidecar written"),
            "UNRESOLVED (F2P 0/1, P2P 69/69)"
        );

        // The result JSON keeps its schema but no longer carries the blob.
        let rewritten: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            rewritten.get("output").and_then(|v| v.as_str()),
            Some(""),
            "migrated result JSON must blank the output field"
        );
        assert_eq!(
            rewritten
                .get("grading_duration_ms")
                .and_then(|v| v.as_u64()),
            Some(48213),
            "migration must preserve every other field"
        );

        // The verdict is read from disk, not from the cache.
        assert_eq!(
            super::super::read_verdict(&path).as_deref(),
            Some("UNRESOLVED (F2P 0/1, P2P 69/69)")
        );
    }

    /// A result the runner overwrote since the last migration carries fresh output
    /// inline; it must win over a stale sidecar left behind by the overwrite.
    #[test]
    fn inline_output_wins_over_a_stale_sidecar() {
        let (_dir, path) = load_with_migration(
            r##"{
              "exerciseName": "two-fer",
              "language": "rust",
              "success": true,
              "exitCode": 0,
              "duration": 12000,
              "output": "OLD VERDICT"
            }"##,
            "result_pi_rust_two_fer.json",
        );
        let sidecar = path.parent().unwrap().join("output_rust_two_fer.txt");
        assert_eq!(fs::read_to_string(&sidecar).unwrap(), "OLD VERDICT");

        // Simulate the runner overwriting the result with a faster success: fresh
        // inline output, the sidecar still holds the previous run's verdict.
        fs::write(
            &path,
            r##"{
              "exerciseName": "two-fer",
              "language": "rust",
              "success": true,
              "exitCode": 0,
              "duration": 9000,
              "output": "NEW VERDICT"
            }"##,
        )
        .unwrap();

        assert_eq!(
            super::super::read_verdict(&path).as_deref(),
            Some("NEW VERDICT"),
            "fresh inline output must beat the stale sidecar"
        );
    }

    /// Every result file written before the grading fields existed — including the
    /// historical Exercism samples — must still load, with the new fields absent
    /// rather than defaulted to a misleading zero, and no verdict to read.
    #[test]
    fn a_legacy_result_loads_without_the_grading_fields() {
        let (_dir, path) = load_with_migration(
            r##"{
              "exerciseName": "say",
              "language": "javascript",
              "model": "pi-mac-mini-desktop",
              "success": true,
              "exitCode": 0,
              "duration": 12000,
              "startTime": "2024-01-01T00:00:00Z",
              "endTime": "2024-01-01T00:00:12Z",
              "modelTimeMs": 9000,
              "toolTimeMs": 3000,
              "output": ""
            }"##,
            "result_pi_javascript_say.json",
        );

        assert!(
            super::super::read_verdict(&path).is_none(),
            "no verdict on a legacy result"
        );
        // Empty output means nothing to migrate: no sidecar, file untouched.
        assert!(
            !path
                .parent()
                .unwrap()
                .join("output_javascript_say.txt")
                .exists(),
            "empty output must not produce a sidecar"
        );

        let cached = ResultService::load_cached_result(&path)
            .expect("load must not error")
            .expect("a legacy result must load");
        assert!(
            cached.error_message.is_none(),
            "no error message on a successful legacy result"
        );
        assert_eq!(
            cached.grading_duration_ms, None,
            "grading duration must stay None, not become 0"
        );
        assert!(
            !cached.results.iter().any(|m| m.contains_key("output")),
            "the cache must never hold the output attachment"
        );
    }

    // =====================================================================
    // MMLU result-cache identity and newest-result-wins merge
    // =====================================================================

    /// Serialize one result the way the persister writes it: duration in seconds,
    /// RFC3339 end time kept verbatim, explicit attempts counter.
    fn result_json(
        category: Category,
        language: &str,
        exercise: &str,
        success: bool,
        end_time: &str,
        attempts: u64,
        duration_ms: u64,
    ) -> String {
        serde_json::to_string(
            &AgentResult::builder()
                .category(category)
                .exercise_name(exercise.to_string())
                .language(language.to_string())
                .success(success)
                .duration_ms(duration_ms)
                .model("m".to_string())
                .end_time(end_time.to_string())
                .attempts(attempts)
                .build(),
        )
        .expect("serialize result")
    }

    /// Write one result file at `{dir}/{run_dir}/{category_subdir?}/{filename}`.
    fn write_result_at(
        dir: &Path,
        run_dir: &str,
        category_subdir: Option<&str>,
        filename: &str,
        json: &str,
    ) {
        let mut target = dir.join(run_dir);
        if let Some(cat) = category_subdir {
            target = target.join(cat);
        }
        fs::create_dir_all(&target).expect("create run dir");
        fs::write(target.join(filename), json).expect("write result");
    }

    /// Cache identity: MMLU gets the deterministic category-qualified key, while
    /// every non-MMLU category keeps the exact legacy `{directory}/{language}/
    /// {exercise}` key (unknown/empty categories included, since they parse to
    /// polyglot).
    #[test]
    fn cache_key_is_legacy_for_non_mmlu_and_category_qualified_for_mmlu() {
        assert_eq!(
            super::super::cache_key_for(
                "direct-m",
                "college_biology",
                "college_biology-0001",
                "mmlu"
            ),
            "direct-m/college_biology/college_biology-0001/mmlu"
        );
        // Case-insensitive MMLU still collapses onto the one canonical key.
        assert_eq!(
            super::super::cache_key_for("direct-m", "astro", "astro-1", "MMLU"),
            "direct-m/astro/astro-1/mmlu"
        );
        for cat in ["polyglot", "aoc2015", "sweb", "", "garbage"] {
            assert_eq!(
                super::super::cache_key_for("pi-m", "rust", "two-fer", cat),
                "pi-m/rust/two-fer",
                "category {cat:?} must keep the legacy key"
            );
        }
    }

    /// An MMLU record and a non-MMLU record sharing directory/language/exercise
    /// must not collide: they land on distinct keys and both survive the load.
    /// Before category-aware identity both collapsed onto the legacy key and one
    /// was silently dropped before `mmlu_ranking` ever saw it.
    #[test]
    fn mmlu_and_non_mmlu_sharing_directory_language_exercise_do_not_collide() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lang = "college_biology";
        let ex = "college_biology-0001";
        let t = "2026-01-01T00:00:00+00:00";

        // MMLU record under the category subdirectory ...
        write_result_at(
            dir.path(),
            "direct-m",
            Some("mmlu"),
            "result_direct_college_biology_college_biology-0001.json",
            &result_json(Category::Mmlu, lang, ex, true, t, 1, 1_000),
        );
        // ... and a polyglot record directly under the SAME run dir with the SAME
        // language/exercise.
        write_result_at(
            dir.path(),
            "direct-m",
            None,
            "result_direct_college_biology_college_biology-0001.json",
            &result_json(Category::Polyglot, lang, ex, true, t, 1, 1_000),
        );

        let service = ResultService::empty(dir.path().to_path_buf());
        service.load_all_results();

        let cached = recover_poisoned(service.cached_results.read());
        assert_eq!(
            cached.len(),
            2,
            "MMLU and polyglot must not collapse into one cache key"
        );
        assert!(cached.contains_key("direct-m/college_biology/college_biology-0001/mmlu"));
        assert!(cached.contains_key("direct-m/college_biology/college_biology-0001"));
        assert_eq!(
            cached["direct-m/college_biology/college_biology-0001/mmlu"].category,
            "mmlu"
        );
        assert_eq!(
            cached["direct-m/college_biology/college_biology-0001"].category,
            "polyglot"
        );
        drop(cached);

        // The MMLU ranking sees only the MMLU record.
        let ranking = service.mmlu_ranking();
        assert_eq!(ranking.models.len(), 1);
        assert_eq!(ranking.models[0].questions, 1);
    }

    /// Duplicate MMLU records that collapse onto one cache key resolve
    /// newest-result-wins, independent of the order rayon happens to read them in.
    /// The newest run is wrong AND slower; correctness and duration must never
    /// rescue the older run. End timestamps carry nanosecond precision within one
    /// second.
    #[test]
    fn duplicate_mmlu_records_merge_newest_wrong_and_slower_regardless_of_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lang = "college_biology";
        let ex = "college_biology-0001";

        // Three reruns of the same question in the same run dir. Distinct filenames
        // let them coexist on disk, but identical directory/language/exercise put
        // them all on one cache key. The two older runs are correct; the newest is
        // wrong and slower.
        write_result_at(
            dir.path(),
            "direct-m",
            Some("mmlu"),
            "result_direct_college_biology_college_biology-0001.json",
            &result_json(
                Category::Mmlu,
                lang,
                ex,
                true,
                "2026-01-01T00:00:00.100000000+00:00",
                1,
                1_000,
            ),
        );
        write_result_at(
            dir.path(),
            "direct-m",
            Some("mmlu"),
            "result_direct_college_biology_college_biology-0001_b.json",
            &result_json(
                Category::Mmlu,
                lang,
                ex,
                true,
                "2026-01-01T00:00:00.200000000+00:00",
                1,
                1_000,
            ),
        );
        write_result_at(
            dir.path(),
            "direct-m",
            Some("mmlu"),
            "result_direct_college_biology_college_biology-0001_c.json",
            &result_json(
                Category::Mmlu,
                lang,
                ex,
                false,
                "2026-01-01T00:00:00.900000000+00:00",
                1,
                60_000,
            ),
        );

        // Every independent load must reach the same verdict: the newest (wrong,
        // slower) run. A traversal-order merge would let rayon's order flip this.
        for attempt in 0..5 {
            let service = ResultService::empty(dir.path().to_path_buf());
            service.load_all_results();
            let cached = recover_poisoned(service.cached_results.read());
            assert_eq!(
                cached.len(),
                1,
                "duplicates collapse onto one cache key (load {attempt})"
            );
            let winner = cached.values().next().expect("the merged entry");
            assert_eq!(
                winner.timestamp.as_deref(),
                Some("2026-01-01T00:00:00.900000000+00:00"),
                "the newest run must win, not an older correct one (load {attempt})"
            );
            assert_eq!(
                winner.successful, 0,
                "the newest (wrong, slower) run decides (load {attempt})"
            );
            drop(cached);

            let ranking = service.mmlu_ranking();
            assert_eq!(ranking.models.len(), 1, "load {attempt}");
            assert_eq!(ranking.models[0].questions, 1, "load {attempt}");
            assert_eq!(
                ranking.models[0].correct, 0,
                "newest wrong run decides the ranking (load {attempt})"
            );
        }
    }

    /// Attempts tie-break: when two duplicate MMLU records carry the exact same
    /// end timestamp, the higher persisted `attempts` counter is the later save and
    /// wins - even when it is the wrong answer.
    #[test]
    fn duplicate_mmlu_records_with_equal_timestamps_break_tie_on_attempts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lang = "college_biology";
        let ex = "college_biology-0001";
        const T: &str = "2026-01-01T00:00:00.500000000+00:00";

        write_result_at(
            dir.path(),
            "direct-m",
            Some("mmlu"),
            "result_direct_college_biology_college_biology-0001.json",
            &result_json(Category::Mmlu, lang, ex, true, T, 1, 1_000),
        );
        write_result_at(
            dir.path(),
            "direct-m",
            Some("mmlu"),
            "result_direct_college_biology_college_biology-0001_b.json",
            &result_json(Category::Mmlu, lang, ex, false, T, 2, 1_000),
        );

        let service = ResultService::empty(dir.path().to_path_buf());
        service.load_all_results();
        let cached = recover_poisoned(service.cached_results.read());
        assert_eq!(cached.len(), 1);
        let winner = cached.values().next().expect("the merged entry");
        assert_eq!(
            winner.attempts, 2,
            "the higher attempts counter is the later save"
        );
        assert_eq!(
            winner.successful, 0,
            "and it wins the tie even though it is the wrong answer"
        );
        drop(cached);
    }

    /// Order-independence, deterministically: `update_single_result` merges one
    /// record at a time, so feeding the older and the newer record in both orders
    /// must always leave the newest in the cache.
    #[test]
    fn update_single_result_resolves_mmlu_duplicates_in_both_input_orders() {
        let lang = "college_biology";
        let ex = "college_biology-0001";
        let older = result_json(
            Category::Mmlu,
            lang,
            ex,
            true,
            "2026-01-01T00:00:00.100000000+00:00",
            1,
            1_000,
        );
        let newer = result_json(
            Category::Mmlu,
            lang,
            ex,
            false,
            "2026-01-01T00:00:00.900000000+00:00",
            1,
            60_000,
        );

        for newer_first in [false, true] {
            let dir = tempfile::tempdir().expect("tempdir");
            let mmlu_dir = dir.path().join("direct-m").join("mmlu");
            fs::create_dir_all(&mmlu_dir).unwrap();
            let older_path =
                mmlu_dir.join("result_direct_college_biology_college_biology-0001.json");
            let newer_path =
                mmlu_dir.join("result_direct_college_biology_college_biology-0001_b.json");
            fs::write(&older_path, &older).unwrap();
            fs::write(&newer_path, &newer).unwrap();

            let service = ResultService::empty(dir.path().to_path_buf());
            if newer_first {
                service.update_single_result(&newer_path);
                service.update_single_result(&older_path);
            } else {
                service.update_single_result(&older_path);
                service.update_single_result(&newer_path);
            }

            let cached = recover_poisoned(service.cached_results.read());
            assert_eq!(cached.len(), 1, "newer_first={newer_first}");
            let winner = cached.values().next().expect("the merged entry");
            assert_eq!(
                winner.timestamp.as_deref(),
                Some("2026-01-01T00:00:00.900000000+00:00"),
                "the newest run must survive regardless of merge order (newer_first={newer_first})"
            );
            assert_eq!(winner.successful, 0, "newer_first={newer_first}");
            drop(cached);
        }
    }
}
