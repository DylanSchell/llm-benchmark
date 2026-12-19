//! RunStatus enum — the wire format for run/session status.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Status of a benchmark run / queue item.
///
/// The SCREAMING_CASE variants are the wire format: serde derives them verbatim and
/// every stored result file plus the dashboard templates/JS read that spelling, so
/// `upper_case_acronyms` cannot be honoured here without breaking every stored
/// result and template.
#[allow(clippy::upper_case_acronyms)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunStatus {
    PENDING,
    RUNNING,
    /// Agent phase finished; grading (test/eval execution) still running in a
    /// detached task. Active but not terminal — the verdict is not saved yet.
    GRADING,
    COMPLETED,
    FAILED,
    CANCELLED,
}

impl RunStatus {
    /// Active = still in flight, no verdict saved yet. GRADING counts: the item
    /// holds a pod and an in-flight grading task, so active-session counts and
    /// the cancellability check must include it.
    pub fn is_active(&self) -> bool {
        matches!(self, Self::PENDING | Self::RUNNING | Self::GRADING)
    }
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// SCREAMING_CASE is the wire format: stored result files and the dashboard
    /// read the variant spelling verbatim, so serde must round-trip it exactly.
    #[test]
    fn grading_serde_round_trip() {
        let json = serde_json::to_string(&RunStatus::GRADING).unwrap();
        assert_eq!(json, "\"GRADING\"");
        let back: RunStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(back, RunStatus::GRADING);
    }

    #[test]
    fn grading_is_active() {
        assert!(RunStatus::GRADING.is_active());
        // Active set is exactly PENDING | RUNNING | GRADING.
        assert!(RunStatus::PENDING.is_active());
        assert!(RunStatus::RUNNING.is_active());
        assert!(!RunStatus::COMPLETED.is_active());
        assert!(!RunStatus::FAILED.is_active());
        assert!(!RunStatus::CANCELLED.is_active());
    }

    #[test]
    fn display_matches_wire_format() {
        assert_eq!(RunStatus::GRADING.to_string(), "GRADING");
    }
}
