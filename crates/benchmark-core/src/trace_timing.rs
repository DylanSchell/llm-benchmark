//! Timing extraction from agent traces.
//!
//! Pi writes one JSONL event per line. Assistant messages carry the API call duration in
//! `message.durationMs`; tool results carry the tool execution duration in the same field.
//! Older traces predate `durationMs`, so the timestamp gap from the previous event is used as a
//! fallback. The gap was validated against newer traces and matches the reported duration within
//! ~25 ms per turn.
//!
//! These are model time and tool time, not wall-clock: setup, pod startup, pi shutdown and trace
//! serialisation are deliberately excluded.

use chrono::{DateTime, FixedOffset};
use serde_json::Value;
use std::fs;
use std::path::Path;

/// Model and tool execution time extracted from one agent trace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TraceTimings {
    /// Sum of assistant API-call durations.
    pub model_time_ms: u64,
    /// Sum of tool-result execution durations.
    pub tool_time_ms: u64,
}

/// Parse a pi JSONL trace and return model/tool timings.
///
/// Missing or unreadable traces yield zeros. Lines that are not JSON, or events that are neither
/// assistant nor tool results, are ignored.
pub fn parse_trace_timings(path: &Path) -> TraceTimings {
    let Ok(content) = fs::read_to_string(path) else {
        return TraceTimings::default();
    };

    let mut timings = TraceTimings::default();
    let mut previous: Option<DateTime<FixedOffset>> = None;

    for line in content.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };

        let timestamp = value
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok());

        let role = value
            .pointer("/message/role")
            .and_then(Value::as_str)
            .unwrap_or_default();

        if role == "assistant" || role == "toolResult" {
            let reported = value
                .pointer("/message/durationMs")
                .and_then(Value::as_u64)
                .unwrap_or(0);

            let elapsed = if reported > 0 {
                reported
            } else if let (Some(prev), Some(now)) = (previous, timestamp) {
                (now - prev).num_milliseconds().max(0) as u64
            } else {
                0
            };

            if role == "assistant" {
                timings.model_time_ms += elapsed;
            } else {
                timings.tool_time_ms += elapsed;
            }
        }

        if let Some(ts) = timestamp {
            previous = Some(ts);
        }
    }

    timings
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn write_trace(tag: &str, content: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "trace-timing-{}-{}-{}.jsonl",
            tag,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn reported_durations_are_summed() {
        let trace = r#"{"type":"session","timestamp":"2026-01-01T00:00:00.000Z"}
{"type":"message","timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"assistant","durationMs":1200}}
{"type":"message","timestamp":"2026-01-01T00:00:02.000Z","message":{"role":"toolResult","toolName":"bash","durationMs":300}}
{"type":"message","timestamp":"2026-01-01T00:00:03.000Z","message":{"role":"assistant","durationMs":700}}
{"type":"message","timestamp":"2026-01-01T00:00:03.100Z","message":{"role":"toolResult","toolName":"read","durationMs":50}}
"#;
        let path = write_trace("reported", trace);
        let timings = parse_trace_timings(&path);
        assert_eq!(timings.model_time_ms, 1900);
        assert_eq!(timings.tool_time_ms, 350);
        fs::remove_file(path).ok();
    }

    #[test]
    fn timestamp_gaps_are_the_old_trace_fallback() {
        let trace = r#"{"type":"session","timestamp":"2026-01-01T00:00:00.000Z"}
{"type":"message","timestamp":"2026-01-01T00:00:00.100Z","message":{"role":"user"}}
{"type":"message","timestamp":"2026-01-01T00:00:01.500Z","message":{"role":"assistant"}}
{"type":"message","timestamp":"2026-01-01T00:00:02.000Z","message":{"role":"toolResult","toolName":"bash"}}
{"type":"message","timestamp":"2026-01-01T00:00:02.400Z","message":{"role":"assistant"}}
"#;
        let path = write_trace("gaps", trace);
        let timings = parse_trace_timings(&path);
        assert_eq!(timings.model_time_ms, 1400 + 400);
        assert_eq!(timings.tool_time_ms, 500);
        fs::remove_file(path).ok();
    }

    #[test]
    fn missing_trace_is_zero() {
        let timings = parse_trace_timings(Path::new("/nonexistent/trace.jsonl"));
        assert_eq!(timings, TraceTimings::default());
    }
}
